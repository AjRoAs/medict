//! fluid-speech-rs (Candle) on the CPU, with NVIDIA's Transformers-format TDT v3 weights.
//!
//! usage: bench-candle <safetensors model dir> <list.tsv> <repeats>

use asr_bench::{emit_summary, read_list, run_all};
use fluid_speech::{DeviceArg, Engine, LoadOptions};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let [_, model_dir, list, repeats] = args.as_slice() else {
        return Err("usage: bench-candle <model dir> <list.tsv> <repeats>".into());
    };
    let repeats: usize = repeats.parse().map_err(|e| format!("repeats: {e}"))?;
    let clips = read_list(Path::new(list))?;

    let start = Instant::now();
    let mut engine = Engine::open(
        Some(PathBuf::from(model_dir)),
        DeviceArg::Cpu,
        &LoadOptions::default(),
    )
    .map_err(|e| format!("load: {e:#}"))?;
    let load = start.elapsed();
    // Whole clip in one encoder pass, like the other engines (default splits past 40 s);
    // CANDLE_DEFAULT_SPLIT=1 keeps the library's own splitting.
    let default_split = std::env::var_os("CANDLE_DEFAULT_SPLIT").is_some();
    if !default_split {
        engine.opts.max_single_pass_s = 600.0;
    }

    let engine_name = if default_split { "candle-cpu-split:fp32" } else { "candle-cpu:fp32" };
    run_all(engine_name, &clips, repeats, |pcm| {
        engine
            .transcribe(pcm)
            .map(|t| t.text)
            .map_err(|e| format!("run: {e:#}"))
    })?;
    emit_summary(
        engine_name,
        load,
        serde_json::json!({ "rayon_threads": std::env::var("RAYON_NUM_THREADS").ok() }),
    );
    Ok(())
}
