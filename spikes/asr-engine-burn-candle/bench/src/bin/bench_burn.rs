//! parakeet-rs on Burn: CPU (flex, pure Rust) or GPU (wgpu).
//!
//! usage: bench-burn <cpu|gpu> <onnx model dir> <list.tsv> <repeats>

use asr_bench::{emit_summary, read_list, run_all};
use parakeet_rs::{ExecutionConfig, ExecutionProvider, ParakeetTDT, Transcriber};
use std::path::Path;
use std::time::Instant;

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let [_, device, model_dir, list, repeats] = args.as_slice() else {
        return Err("usage: bench-burn <cpu|gpu> <model dir> <list.tsv> <repeats>".into());
    };
    let repeats: usize = repeats.parse().map_err(|e| format!("repeats: {e}"))?;
    let clips = read_list(Path::new(list))?;

    let provider = match device.as_str() {
        "cpu" => ExecutionProvider::BurnCpu,
        #[cfg(feature = "wgpu")]
        "gpu" => ExecutionProvider::BurnWgpu,
        other => return Err(format!("unknown device {other} (gpu needs --features wgpu|vulkan)")),
    };

    let start = Instant::now();
    let config = ExecutionConfig::new().with_execution_provider(provider);
    let mut model =
        ParakeetTDT::from_pretrained(model_dir, Some(config)).map_err(|e| format!("load: {e}"))?;
    let load = start.elapsed();

    let flavour = if cfg!(feature = "x86-v4") { "+x86v4" } else { "" };
    let engine = format!("burn-{device}{flavour}:fp32");
    run_all(&engine, &clips, repeats, |pcm| {
        model
            .transcribe_samples(pcm.to_vec(), 16_000, 1, None)
            .map(|r| r.text)
            .map_err(|e| format!("run: {e}"))
    })?;
    emit_summary(
        &engine,
        load,
        serde_json::json!({ "rayon_threads": std::env::var("RAYON_NUM_THREADS").ok() }),
    );
    Ok(())
}
