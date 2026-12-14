//! Phase-0 parity checks, transcribe-cpp vs transcribe-rs, on the CPU:
//! word timestamps of an ASR model and Silero VAD frame probabilities.
//!
//! usage: parity <asr.gguf> <vad.gguf> <wav>...
//! Prints one JSON line per check.

use asr_bench::read_wav;
use std::path::Path;
use std::time::Instant;
use transcribe_cpp::{
    Backend, BackendMask, Model, ModelOptions, RunOptions, SessionOptions, TimestampKind,
    VadSessionOptions,
};
use transcribe_models::backend::{BackendKind, Cpu};
use transcribe_models::gguf::GgufFile;
use transcribe_models::silero_vad::SileroVad;
use transcribe_models::RunParams;

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let [_, asr, vad, wavs @ ..] = args.as_slice() else {
        return Err("usage: parity <asr.gguf> <vad.gguf> <wav>...".into());
    };
    if wavs.is_empty() {
        return Err("need at least one wav".into());
    }
    transcribe_cpp::init_backends_with(None::<&Path>, BackendMask::CPU)
        .map_err(|e| format!("init backends: {e}"))?;
    let threads_start = thread_count();
    vad_parity(vad, wavs, threads_start)?;
    words_parity(asr, wavs)
}

/// Words of both engines with their times; deltas when the word lists match.
fn words_parity(asr: &str, wavs: &[String]) -> Result<(), String> {
    let model = Model::load_with(
        asr,
        &ModelOptions {
            backend: Backend::Cpu,
            ..Default::default()
        },
    )
    .map_err(|e| format!("cpp load: {e}"))?;
    let mut cpp = model
        .session_with(&SessionOptions {
            n_threads: 8,
            ..Default::default()
        })
        .map_err(|e| format!("cpp session: {e}"))?;
    let mut rs = transcribe_models::load_model(Path::new(asr), BackendKind::Cpu)
        .map_err(|e| format!("rs load: {e}"))?;
    let cpp_opts = RunOptions {
        timestamps: TimestampKind::Word,
        ..Default::default()
    };
    let rs_params = RunParams {
        timestamps: transcribe_models::TimestampKind::Word,
        ..Default::default()
    };
    for wav in wavs {
        let pcm = read_wav(Path::new(wav))?;
        let c = cpp
            .run(&pcm, &cpp_opts)
            .map_err(|e| format!("cpp run: {e}"))?;
        let r = rs
            .run(&pcm, &rs_params)
            .map_err(|e| format!("rs run: {e}"))?;
        let cw: Vec<(String, i64, i64)> = c
            .words
            .iter()
            .map(|w| (w.text.trim().to_string(), w.t0_ms, w.t1_ms))
            .collect();
        let rw: Vec<(String, i64, i64)> = r
            .segments
            .iter()
            .flat_map(|s| &s.words)
            .map(|w| {
                (
                    w.text.trim().to_string(),
                    (w.start * 1000.0).round() as i64,
                    (w.end * 1000.0).round() as i64,
                )
            })
            .collect();
        let same_words = cw.len() == rw.len() && cw.iter().zip(&rw).all(|(a, b)| a.0 == b.0);
        let deltas: Vec<i64> = if same_words {
            cw.iter()
                .zip(&rw)
                .flat_map(|(a, b)| [(a.1 - b.1).abs(), (a.2 - b.2).abs()])
                .collect()
        } else {
            Vec::new()
        };
        println!(
            "{}",
            serde_json::json!({
                "check": "words",
                "wav": wav,
                "cpp_n": cw.len(),
                "rs_n": rw.len(),
                "same_words": same_words,
                "max_dt_ms": deltas.iter().max(),
                "mean_dt_ms": (!deltas.is_empty())
                    .then(|| deltas.iter().sum::<i64>() as f64 / deltas.len() as f64),
                "cpp_first": cw.iter().take(4).collect::<Vec<_>>(),
                "rs_first": rw.iter().take(4).collect::<Vec<_>>(),
            })
        );
    }
    Ok(())
}

/// Silero probabilities frame by frame (as Medict feeds it), per-frame cost,
/// and the threads each engine leaves behind in this process.
fn vad_parity(vad: &str, wavs: &[String], threads_start: Option<usize>) -> Result<(), String> {
    let model = Model::load_with(
        vad,
        &ModelOptions {
            backend: Backend::Cpu,
            ..Default::default()
        },
    )
    .map_err(|e| format!("cpp vad load: {e}"))?;
    let mut cpp = model
        .vad_session_with(&VadSessionOptions { n_threads: 1 })
        .map_err(|e| format!("cpp vad session: {e}"))?;
    let threads_cpp = thread_count();
    let gguf = GgufFile::open(Path::new(vad)).map_err(|e| format!("rs vad gguf: {e}"))?;
    let mut rs = SileroVad::<Cpu>::load(&gguf, &Default::default())
        .map_err(|e| format!("rs vad load: {e}"))?;
    let frame = rs.frame_samples();
    let mut threads_rs = None;
    for wav in wavs {
        let pcm = read_wav(Path::new(wav))?;
        let n = pcm.len() / frame;
        cpp.stream_reset();
        rs.reset();
        let (mut pc, mut pr) = (Vec::with_capacity(n), Vec::with_capacity(n));
        let (mut tc, mut tr) = (0.0f64, 0.0f64);
        for f in pcm.chunks_exact(frame) {
            let t = Instant::now();
            pc.extend(
                cpp.stream_feed(f)
                    .map_err(|e| format!("cpp vad: {e}"))?
                    .probs,
            );
            tc += t.elapsed().as_secs_f64();
            let t = Instant::now();
            pr.extend(rs.score_frames(f, 1).map_err(|e| format!("rs vad: {e}"))?);
            tr += t.elapsed().as_secs_f64();
        }
        threads_rs = thread_count();
        let diff: Vec<f32> = pc.iter().zip(&pr).map(|(a, b)| (a - b).abs()).collect();
        let flips = pc
            .iter()
            .zip(&pr)
            .filter(|(a, b)| (**a > 0.5) != (**b > 0.5))
            .count();
        println!(
            "{}",
            serde_json::json!({
                "check": "vad",
                "wav": wav,
                "frames": n,
                "max_abs_diff": diff.iter().cloned().fold(0.0f32, f32::max),
                "mean_abs_diff": diff.iter().sum::<f32>() / diff.len().max(1) as f32,
                "decision_flips_at_0.5": flips,
                "cpp_us_per_frame": tc / n.max(1) as f64 * 1e6,
                "rs_us_per_frame": tr / n.max(1) as f64 * 1e6,
            })
        );
    }
    println!(
        "{}",
        serde_json::json!({
            "check": "vad_threads",
            "process_threads_start": threads_start,
            "after_cpp_vad": threads_cpp,
            "after_rs_vad": threads_rs,
        })
    );
    Ok(())
}

/// Threads of this process (Windows only).
fn thread_count() -> Option<usize> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        };
        let pid = std::process::id();
        // SAFETY: snapshot handle checked and closed; entry sized before use.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut count = 0;
            let mut ok = Thread32First(snap, &mut entry);
            while ok != 0 {
                if entry.th32OwnerProcessID == pid {
                    count += 1;
                }
                ok = Thread32Next(snap, &mut entry);
            }
            CloseHandle(snap);
            Some(count)
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}
