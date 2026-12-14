//! Trial engine: transcribe-rs (the pure-Rust port of transcribe.cpp) behind
//! the same worker protocol. Selected at run time with `MEDICT_ENGINE=rust`
//! (CPU) or `MEDICT_ENGINE=rust-gpu` (wgpu) in a build with the `rust-engine`
//! feature. Only batch runs: the loaded model reports no native streaming, so
//! Medict decodes live audio in pause-cut chunks.
//!
//! The protocol keeps transcribe-cpp's types; this module converts at the
//! edge so the supervisor and transcription code stay untouched.

use super::protocol::LoadedInfo;
use crate::models::model_capabilities::{CapabilityProber, GgufHeaderProber};
use std::path::Path;
use transcribe_cpp::{
    Capabilities, RunOptions, Segment, Task, TimestampKind, Timings, Transcript, Word,
};
use transcribe_models::backend::BackendKind;
use transcribe_models::session::Session as RsSession;
use transcribe_models::{Feature, RunParams};

/// Env var that selects this engine in the worker.
pub const ENGINE_ENV: &str = "MEDICT_ENGINE";

/// The backend requested through [`ENGINE_ENV`], or `None` for transcribe.cpp.
pub fn requested(cpu_only: bool) -> Option<BackendKind> {
    match std::env::var(ENGINE_ENV).ok()?.as_str() {
        "rust" => Some(BackendKind::Cpu),
        // A CPU-only worker is the GPU fallback: honour it here too.
        "rust-gpu" if cpu_only => Some(BackendKind::Cpu),
        "rust-gpu" => Some(BackendKind::Gpu),
        _ => None,
    }
}

/// A loaded transcribe-rs model.
pub struct Engine {
    session: Box<dyn RsSession>,
}

/// Loads `path` and describes it the way the transcribe.cpp path does.
pub fn load(path: &Path, backend: BackendKind) -> Result<(Engine, LoadedInfo), String> {
    let session = transcribe_models::load_model(path, backend)
        .map_err(|e| format!("Failed to load model: {e}"))?;
    let probe = GgufHeaderProber.probe_file(path);
    let on_gpu = backend == BackendKind::Gpu;
    let supports_translate = probe.supports_translation.unwrap_or(false);
    let info = LoadedInfo {
        arch: session.arch().to_string(),
        variant: probe.variant.unwrap_or_default(),
        backend: if on_gpu { "wgpu" } else { "cpu" }.to_string(),
        device: if on_gpu {
            "wgpu default adapter"
        } else {
            "CPU"
        }
        .to_string(),
        device_uuid: None,
        on_gpu,
        capabilities: Capabilities {
            native_sample_rate: 16_000,
            languages: probe.languages.unwrap_or_default(),
            translate_target_languages: if supports_translate {
                vec!["en".to_string()]
            } else {
                Vec::new()
            },
            max_timestamp_kind: if session.supports(Feature::Timestamps) {
                TimestampKind::Word
            } else {
                TimestampKind::None
            },
            supports_language_detect: probe.supports_language_detect.unwrap_or(false),
            supports_translate,
            // shortcut: no stream adapter yet, so live audio goes through
            // Medict's chunked path; map transcribe_core::stream when needed.
            supports_streaming: false,
            supports_spec_decode: false,
            max_audio_ms: 0,
        },
        supports_initial_prompt: session.supports(Feature::Prompting),
        // Whisper handles long audio in one run; other families get chunked.
        supports_long_form: session.arch() == "whisper",
        supports_vocabulary: session.supports(Feature::Vocabulary),
    };
    Ok((Engine { session }, info))
}

impl Engine {
    /// One batch run over 16 kHz mono `pcm`.
    pub fn run(&mut self, pcm: &[f32], options: &RunOptions) -> Result<Transcript, String> {
        let params = run_params(options);
        let result = self.session.run(pcm, &params).map_err(|e| e.to_string())?;
        Ok(transcript(result))
    }
}

fn run_params(options: &RunOptions) -> RunParams {
    use transcribe_models::{Task as RsTask, TimestampKind as RsTs};
    RunParams {
        task: match options.task {
            Task::Translate => RsTask::Translate,
            Task::Instruct => RsTask::Instruct,
            _ => RsTask::Transcribe,
        },
        language: options.language.clone(),
        prompt: options.prompt.clone(),
        prefix: options.prefix.clone(),
        timestamps: match options.timestamps {
            TimestampKind::None => RsTs::None,
            TimestampKind::Auto => RsTs::Auto,
            TimestampKind::Segment => RsTs::Segment,
            TimestampKind::Word => RsTs::Word,
            TimestampKind::Token => RsTs::Token,
        },
        phrases: options.vocabulary.clone(),
        ..RunParams::default()
    }
}

fn ms(seconds: f64) -> i64 {
    (seconds * 1000.0).round() as i64
}

fn transcript(result: transcribe_models::Transcript) -> Transcript {
    let mut segments = Vec::with_capacity(result.segments.len());
    let mut words = Vec::new();
    for (seg_index, segment) in result.segments.iter().enumerate() {
        let first_word = words.len() as i32;
        words.extend(segment.words.iter().map(|w| Word {
            t0_ms: ms(w.start),
            t1_ms: ms(w.end),
            seg_index: seg_index as i32,
            text: w.text.clone(),
            ..Word::default()
        }));
        segments.push(Segment {
            t0_ms: ms(segment.start),
            t1_ms: ms(segment.end),
            first_word,
            n_words: words.len() as i32 - first_word,
            text: segment.text.clone(),
            ..Segment::default()
        });
    }
    let timestamp_kind = if !words.is_empty() {
        TimestampKind::Word
    } else if !segments.is_empty() {
        TimestampKind::Segment
    } else {
        TimestampKind::None
    };
    Transcript {
        raw_text: result.text.clone(),
        text: result.text,
        language: result.language,
        timestamp_kind,
        segments,
        words,
        timings: Timings {
            decode_ms: (result.decode_secs * 1000.0) as f32,
            ..Timings::default()
        },
        ..Transcript::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_flattened_with_segment_indices() {
        let word = |text: &str, start, end| transcribe_models::Word {
            start,
            end,
            text: text.to_string(),
        };
        let seg = |start, end, words: Vec<transcribe_models::Word>| transcribe_models::Segment {
            start,
            end,
            text: words.iter().map(|w| w.text.as_str()).collect(),
            words,
            speaker: None,
        };
        let mut result = transcribe_models::Transcript::new("hola mundo adiós".into());
        result.segments = vec![
            seg(
                0.0,
                1.0,
                vec![word("hola", 0.1, 0.4), word(" mundo", 0.5, 0.9)],
            ),
            seg(1.0, 2.0, vec![word(" adiós", 1.2, 1.6)]),
        ];
        let t = transcript(result);
        assert_eq!(t.timestamp_kind, TimestampKind::Word);
        assert_eq!(t.words.len(), 3);
        assert_eq!(
            (t.words[2].seg_index, t.words[2].t0_ms, t.words[2].t1_ms),
            (1, 1200, 1600)
        );
        assert_eq!((t.segments[1].first_word, t.segments[1].n_words), (2, 1));
        assert_eq!(t.raw_text, t.text);
    }
}
