//! transcribe-cpp (ggml) on the CPU, the way Medict's worker drives it.
//!
//! usage: bench-ggml <model.gguf> <list.tsv> <repeats> <threads>

use asr_bench::{emit_summary, read_list, run_all};
use std::path::Path;
use std::time::Instant;
use transcribe_cpp::{Backend, BackendMask, Model, ModelOptions, RunOptions, SessionOptions};

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let [_, model, list, repeats, threads] = args.as_slice() else {
        return Err("usage: bench-ggml <model.gguf> <list.tsv> <repeats> <threads>".into());
    };
    let repeats: usize = repeats.parse().map_err(|e| format!("repeats: {e}"))?;
    let threads: i32 = threads.parse().map_err(|e| format!("threads: {e}"))?;
    let clips = read_list(Path::new(list))?;

    transcribe_cpp::init_backends_with(None::<&Path>, BackendMask::CPU)
        .map_err(|e| format!("init backends: {e}"))?;

    let start = Instant::now();
    let model = Model::load_with(
        model,
        &ModelOptions {
            backend: Backend::Cpu,
            ..Default::default()
        },
    )
    .map_err(|e| format!("load: {e}"))?;
    let mut session = model
        .session_with(&SessionOptions {
            n_threads: threads,
            ..Default::default()
        })
        .map_err(|e| format!("session: {e}"))?;
    let load = start.elapsed();

    let engine = format!(
        "ggml-cpu:{}",
        Path::new(model_name(&args[1])).display()
    );
    let options = RunOptions::default();
    run_all(&engine, &clips, repeats, |pcm| {
        session
            .run(pcm, &options)
            .map(|t| t.text)
            .map_err(|e| format!("run: {e}"))
    })?;
    emit_summary(
        &engine,
        load,
        serde_json::json!({ "threads": threads, "backend": model.backend() }),
    );
    Ok(())
}

fn model_name(path: &str) -> &str {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
}
