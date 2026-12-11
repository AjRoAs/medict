//! Shared harness: clip list, WAV loading, timing records, peak memory.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// One clip to transcribe: id and 16 kHz mono WAV path.
pub struct Clip {
    pub id: String,
    pub path: PathBuf,
}

/// Reads `<id>\t<wav path>` lines.
pub fn read_list(path: &Path) -> Result<Vec<Clip>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let (id, wav) = l
                .split_once('\t')
                .ok_or_else(|| format!("bad list line: {l}"))?;
            Ok(Clip {
                id: id.to_string(),
                path: PathBuf::from(wav.trim()),
            })
        })
        .collect()
}

/// Loads a 16 kHz mono WAV as f32 samples in [-1, 1].
pub fn read_wav(path: &Path) -> Result<Vec<f32>, String> {
    let reader = hound::WavReader::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let spec = reader.spec();
    if spec.sample_rate != 16_000 || spec.channels != 1 {
        return Err(format!(
            "{}: need 16 kHz mono, got {} Hz x{}",
            path.display(),
            spec.sample_rate,
            spec.channels
        ));
    }
    match spec.sample_format {
        hound::SampleFormat::Int => reader
            .into_samples::<i16>()
            .map(|s| s.map(|v| f32::from(v) / 32768.0))
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string()),
        hound::SampleFormat::Float => reader
            .into_samples::<f32>()
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string()),
    }
}

/// Prints one JSON line for a run.
pub fn emit_run(engine: &str, clip: &Clip, samples: usize, run: usize, wall: Duration, text: &str) {
    let audio_s = samples as f64 / 16_000.0;
    let wall_s = wall.as_secs_f64();
    println!(
        "{}",
        serde_json::json!({
            "kind": "run",
            "engine": engine,
            "clip": clip.id,
            "run": run,
            "audio_s": audio_s,
            "wall_s": wall_s,
            "rtf": wall_s / audio_s,
            "text": text,
        })
    );
}

/// Prints the load time and the process's peak working set.
pub fn emit_summary(engine: &str, load: Duration, extra: serde_json::Value) {
    println!(
        "{}",
        serde_json::json!({
            "kind": "summary",
            "engine": engine,
            "load_s": load.as_secs_f64(),
            "peak_rss_mb": peak_rss_mb(),
            "extra": extra,
        })
    );
}

/// Peak working set of this process in MiB (Windows only; None elsewhere).
pub fn peak_rss_mb() -> Option<f64> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        counters.cb = size;
        // SAFETY: valid pseudo-handle and a correctly sized, writable struct.
        let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
        (ok != 0).then(|| counters.PeakWorkingSetSize as f64 / (1024.0 * 1024.0))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Runs `transcribe` over every clip `repeats` times. The very first call is
/// the cold run (run 0); it is reported like the others and told apart later.
pub fn run_all(
    engine: &str,
    clips: &[Clip],
    repeats: usize,
    mut transcribe: impl FnMut(&[f32]) -> Result<String, String>,
) -> Result<(), String> {
    for clip in clips {
        let pcm = read_wav(&clip.path)?;
        for run in 0..repeats {
            let start = std::time::Instant::now();
            let text = transcribe(&pcm)?;
            emit_run(engine, clip, pcm.len(), run, start.elapsed(), &text);
        }
    }
    Ok(())
}
