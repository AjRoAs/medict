//! transcribe-rs (pure-Rust port of transcribe.cpp, Burn) on the same GGUF.
//!
//! usage: bench-rs <cpu|gpu> <model.gguf> <list.tsv> <repeats>
//! Threads: `RAYON_NUM_THREADS`.

use asr_bench::{emit_summary, read_list, run_all};
use std::path::Path;
use std::time::Instant;
use transcribe_models::backend::BackendKind;
use transcribe_models::RunParams;

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let [_, device, model, list, repeats] = args.as_slice() else {
        return Err("usage: bench-rs <cpu|gpu> <model.gguf> <list.tsv> <repeats>".into());
    };
    let repeats: usize = repeats.parse().map_err(|e| format!("repeats: {e}"))?;
    let clips = read_list(Path::new(list))?;
    let backend = match device.as_str() {
        "cpu" => BackendKind::Cpu,
        "gpu" => BackendKind::Gpu,
        other => return Err(format!("unknown device {other}")),
    };

    let start = Instant::now();
    let mut session = transcribe_models::load_model(Path::new(model), backend)
        .map_err(|e| format!("load: {e}"))?;
    let load = start.elapsed();

    let stem = Path::new(model)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(model);
    let engine = format!("rs-{device}:{stem}");
    let params = RunParams::default();
    run_all(&engine, &clips, repeats, |pcm| {
        session
            .run(pcm, &params)
            .map(|t| t.text)
            .map_err(|e| format!("run: {e}"))
    })?;
    emit_summary(&engine, load, serde_json::json!({ "arch": session.arch() }));
    Ok(())
}
