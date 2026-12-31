//! The speech engine inside the worker: transcribe-rs (the pure-Rust port of
//! transcribe.cpp). The protocol keeps transcribe-cpp's plain data types; this
//! module converts at the edge so the supervisor and transcription code stay
//! untouched.

use super::protocol::{device_key, DeviceInfo, DeviceSelector, LoadedInfo};
use crate::models::model_capabilities::{CapabilityProber, GgufHeaderProber};
use log::warn;
use std::path::Path;
use transcribe_core::stream::{StreamConfig, Streamer};
use transcribe_cpp_types::{
    Backend, Capabilities, DeviceType, Itn, Pnc, RunOptions, Segment, StreamText, StreamUpdate,
    Task, TimestampKind, Timings, Transcript, TranscriptStyle, Word,
};
use transcribe_models::backend::BackendKind;
use transcribe_models::lora_train::{train_lora, TrainConfig, TrainSample};
use transcribe_models::session::Session as RsSession;
use transcribe_models::{Feature, LoadOptions, RunParams};

/// Compute devices: the CPU, plus every wgpu adapter unless `cpu_only`.
/// Enumerating adapters runs GPU driver code, so a CPU-only worker never does.
pub fn devices(cpu_only: bool) -> Vec<DeviceInfo> {
    let cpu = |name: String| DeviceInfo {
        key: device_key("cpu", None, "CPU"),
        name: "CPU".to_string(),
        description: name,
        kind: "cpu".to_string(),
        device_type: DeviceType::Cpu,
        device_id: None,
        device_uuid: None,
        memory_total: 0,
        index: Some(0),
    };
    if cpu_only {
        return vec![cpu("CPU".to_string())];
    }
    transcribe_models::backend::list_devices()
        .into_iter()
        .enumerate()
        .map(|(index, d)| match d.kind {
            BackendKind::Cpu => cpu(d.name),
            BackendKind::Gpu => DeviceInfo {
                key: device_key("wgpu", None, &d.name),
                name: d.name.clone(),
                description: d.name,
                kind: "wgpu".to_string(),
                device_type: DeviceType::Gpu,
                device_id: None,
                device_uuid: None,
                memory_total: 0,
                index: Some(index),
            },
        })
        .collect()
}

/// The GPU a load runs on, `None` for the CPU. A chosen GPU that is gone leaves
/// the choice automatic; an index that is not there fails.
fn pick(available: &[DeviceInfo], selector: &DeviceSelector) -> Result<Option<DeviceInfo>, String> {
    let best = available.iter().find(|d| d.is_gpu());
    let chosen = match selector {
        DeviceSelector::Auto => best,
        DeviceSelector::Key(key) => available
            .iter()
            .find(|d| d.is_gpu() && d.key == *key)
            .or_else(|| {
                warn!("The chosen device '{key}' is not here; choosing automatically");
                best
            }),
        DeviceSelector::Index(index) => Some(
            available
                .iter()
                .find(|d| d.index == Some(*index))
                .ok_or_else(|| {
                    format!("No compute device with index {index} (see --list-devices)")
                })?,
        )
        .filter(|d| d.is_gpu()),
    };
    Ok(chosen.cloned())
}

/// Whether the model at `model` takes the adapter `lora`; if not, why.
pub fn check_lora(model: &Path, lora: &Path) -> Result<(), String> {
    transcribe_models::check_lora(model, lora).map_err(|e| e.to_string())
}

/// A loaded model.
pub struct Engine {
    session: Box<dyn RsSession>,
}

/// Loads `path`, with the `lora` adapter if any, and describes it for the parent.
pub fn load(
    path: &Path,
    backend: Backend,
    selector: &DeviceSelector,
    lora: Option<&Path>,
    cpu_only: bool,
) -> Result<(Engine, LoadedInfo), String> {
    let probe = GgufHeaderProber.probe_file(path);
    // TinyASR runs on the host only.
    let cpu_only = cpu_only || probe.architecture.as_deref() == Some("tinyasr");
    let gpu = if cpu_only || matches!(backend, Backend::Cpu | Backend::CpuAccel) {
        None
    } else {
        pick(&devices(false), selector)?
    };
    let kind = if gpu.is_some() {
        BackendKind::Gpu
    } else {
        BackendKind::Cpu
    };
    let options = LoadOptions {
        gpu_device: gpu.as_ref().and_then(|d| d.index),
        loras: lora.map(|l| (l.to_path_buf(), 1.0)).into_iter().collect(),
        ..LoadOptions::default()
    };
    let mut session = transcribe_models::load_model_with(path, kind, &options)
        .map_err(|e| format!("Failed to load model: {e}"))?;
    let on_gpu = gpu.is_some();
    let device = gpu.map_or_else(|| "CPU".to_string(), |d| d.name);
    let supports_translate = probe.supports_translation.unwrap_or(false);
    let arch = session.arch().to_string();
    let info = LoadedInfo {
        variant: probe.variant.unwrap_or_default(),
        backend: if on_gpu { "wgpu" } else { "cpu" }.to_string(),
        device,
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
            // Word requests are sent as Auto (see `run_params`), so a family
            // with only segment times answers instead of failing; Medict
            // places one word per run when none come back.
            max_timestamp_kind: if session.supports(Feature::Timestamps) {
                TimestampKind::Word
            } else {
                TimestampKind::None
            },
            supports_language_detect: probe.supports_language_detect.unwrap_or(false),
            supports_translate,
            supports_streaming: session.native_stream().is_some(),
            supports_spec_decode: false,
            max_audio_ms: 0,
        },
        supports_initial_prompt: session.supports(Feature::Prompting),
        // Whisper handles long audio in one run; other families get chunked.
        supports_long_form: arch == "whisper",
        supports_vocabulary: session.supports(Feature::Vocabulary),
        arch,
    };
    Ok((Engine { session }, info))
}

impl Engine {
    /// One batch run over 16 kHz mono `pcm`.
    pub fn run(&mut self, pcm: &[f32], options: &RunOptions) -> Result<Transcript, String> {
        let result = self
            .session
            .run(pcm, &run_params(options))
            .map_err(|e| e.to_string())?;
        Ok(transcript(result))
    }

    /// Starts a stream on the model's own streaming mode. Models without one
    /// are never streamed: Medict decodes them in chunks instead.
    pub fn stream(&mut self, options: &RunOptions) -> Result<Stream<'_>, String> {
        if self.session.native_stream().is_none() {
            return Err(format!("{} does not stream", self.session.arch()));
        }
        let config = StreamConfig {
            native: true,
            ..StreamConfig::default()
        };
        Ok(Stream {
            session: self.session.as_mut(),
            streamer: Streamer::new(config, run_params(options)),
            revision: 0,
            received: 0,
            tentative: String::new(),
        })
    }
}

/// Trains a LoRA adapter for the model at `model` and writes it to `output`.
/// `on_step(done, total)` runs after every sample.
pub fn train(
    model: &Path,
    samples: &[TrainSample],
    epochs: usize,
    output: &Path,
    mut on_step: impl FnMut(usize, usize),
) -> Result<(), String> {
    let config = TrainConfig {
        epochs,
        ..TrainConfig::default()
    };
    train_lora(model, samples, &config, None, &mut |s| {
        on_step(s.sample + 1, s.total)
    })
    .map_err(|e| format!("Training failed: {e}"))?
    .save(output)
    .map_err(|e| format!("Failed to save the adapter: {e}"))
}

/// An active stream over a loaded model.
pub struct Stream<'a> {
    session: &'a mut dyn RsSession,
    streamer: Streamer,
    revision: i32,
    received: usize,
    tentative: String,
}

impl Stream<'_> {
    /// Feeds audio; the text is present only when it changed.
    pub fn feed(&mut self, pcm: &[f32]) -> Result<(StreamUpdate, Option<StreamText>), String> {
        self.received += pcm.len();
        let update = self
            .streamer
            .feed(self.session, pcm)
            .map_err(|e| e.to_string())?;
        Ok(match update {
            Some(u) => {
                let (update, text) = self.changed(&u.committed, u.tentative, false);
                (update, Some(text))
            }
            None => (self.update(false, false, false), None),
        })
    }

    /// Ends the stream: decodes what is left and commits everything.
    pub fn finalize(&mut self) -> Result<(StreamUpdate, StreamText), String> {
        let u = self
            .streamer
            .finish(self.session)
            .map_err(|e| e.to_string())?;
        Ok(self.changed(&u.committed, u.tentative, true))
    }

    /// Drops the stream without a result. Flushing is the only way to clear a
    /// native stream's state; its text is discarded.
    pub fn reset(&mut self) {
        if let Some(native) = self.session.native_stream() {
            if let Err(e) = native.flush() {
                warn!("Stream reset: {}", e);
            }
        }
    }

    fn changed(
        &mut self,
        delta: &str,
        tentative: String,
        is_final: bool,
    ) -> (StreamUpdate, StreamText) {
        let committed_changed = !delta.is_empty();
        let tentative_changed = tentative != self.tentative;
        self.tentative = tentative;
        let update = self.update(committed_changed, tentative_changed, is_final);
        // Medict shows `committed + tentative`, so the separating space
        // belongs to the tentative part.
        let committed = self.streamer.committed_text().to_string();
        let tentative = self.tentative_with_glue(&committed);
        let text = StreamText {
            full: format!("{committed}{tentative}"),
            committed,
            tentative,
        };
        (update, text)
    }

    fn tentative_with_glue(&self, committed: &str) -> String {
        if committed.is_empty() || self.tentative.is_empty() {
            self.tentative.clone()
        } else {
            format!(" {}", self.tentative)
        }
    }

    fn update(
        &mut self,
        committed_changed: bool,
        tentative_changed: bool,
        is_final: bool,
    ) -> StreamUpdate {
        let result_changed = committed_changed || tentative_changed || is_final;
        if result_changed {
            self.revision += 1;
        }
        let received_ms = (self.received as i64) * 1000 / 16_000;
        StreamUpdate {
            result_changed,
            is_final,
            revision: self.revision,
            input_received_ms: received_ms,
            // The native streams don't report how much audio they still hold.
            // Counting all of it as pending gives the supervisor's deadlines
            // the most room: a slow stream must never read as a hang.
            audio_committed_ms: 0,
            buffered_ms: 0,
            committed_changed,
            tentative_changed,
        }
    }
}

fn run_params(options: &RunOptions) -> RunParams {
    use transcribe_core::session::{Toggle, TranscriptStyle as RsStyle};
    use transcribe_models::{Task as RsTask, TimestampKind as RsTs};
    RunParams {
        task: match options.task {
            Task::Translate => RsTask::Translate,
            Task::Instruct => RsTask::Instruct,
            _ => RsTask::Transcribe,
        },
        language: options.language.clone(),
        target_language: options.target_language.clone(),
        prompt: options.prompt.clone(),
        prefix: options.prefix.clone(),
        timestamps: match options.timestamps {
            TimestampKind::None => RsTs::None,
            TimestampKind::Segment => RsTs::Segment,
            // Richest the family has: words where it can, never an error.
            TimestampKind::Auto | TimestampKind::Word | TimestampKind::Token => RsTs::Auto,
        },
        phrases: options.vocabulary.clone(),
        pnc: match options.pnc {
            Pnc::Default => Toggle::Default,
            Pnc::Off => Toggle::Off,
            Pnc::On => Toggle::On,
        },
        itn: match options.itn {
            Itn::Default => Toggle::Default,
            Itn::Off => Toggle::Off,
            Itn::On => Toggle::On,
        },
        transcript_style: match options.transcript_style {
            TranscriptStyle::Default => RsStyle::Default,
            TranscriptStyle::Verbatim => RsStyle::Verbatim,
            TranscriptStyle::Clean => RsStyle::Clean,
        },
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
    fn the_chosen_gpu_is_used_while_it_is_there() {
        let gpu = |index: usize, name: &str| DeviceInfo {
            key: device_key("wgpu", None, name),
            name: name.into(),
            kind: "wgpu".into(),
            device_type: DeviceType::Gpu,
            index: Some(index),
            ..devices(true).remove(0)
        };
        let all = [devices(true).remove(0), gpu(1, "a"), gpu(2, "b")];
        let picked = |s| pick(&all, &s).map(|d| d.and_then(|d| d.index));
        assert_eq!(picked(DeviceSelector::Auto), Ok(Some(1)));
        assert_eq!(picked(DeviceSelector::Key(all[2].key.clone())), Ok(Some(2)));
        assert_eq!(picked(DeviceSelector::Key("gone".into())), Ok(Some(1)));
        assert_eq!(picked(DeviceSelector::Index(0)), Ok(None));
        assert_eq!(picked(DeviceSelector::Index(2)), Ok(Some(2)));
        assert!(picked(DeviceSelector::Index(3)).is_err());
    }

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

    #[test]
    fn format_requests_reach_the_engine() {
        use transcribe_core::session::{Toggle, TranscriptStyle as RsStyle};
        let p = run_params(&RunOptions {
            pnc: Pnc::Off,
            itn: Itn::On,
            transcript_style: TranscriptStyle::Clean,
            ..RunOptions::default()
        });
        assert_eq!(
            (p.pnc, p.itn, p.transcript_style),
            (Toggle::Off, Toggle::On, RsStyle::Clean)
        );
        let p = run_params(&RunOptions::default());
        assert_eq!(
            (p.pnc, p.itn, p.transcript_style),
            (Toggle::Default, Toggle::Default, RsStyle::Default)
        );
    }

    #[test]
    fn word_requests_never_reach_a_family_as_word() {
        let options = |timestamps| RunOptions {
            timestamps,
            ..RunOptions::default()
        };
        use transcribe_models::TimestampKind as RsTs;
        assert_eq!(
            run_params(&options(TimestampKind::Word)).timestamps,
            RsTs::Auto
        );
        assert_eq!(
            run_params(&options(TimestampKind::Token)).timestamps,
            RsTs::Auto
        );
        assert_eq!(
            run_params(&options(TimestampKind::Segment)).timestamps,
            RsTs::Segment
        );
        assert_eq!(
            run_params(&options(TimestampKind::None)).timestamps,
            RsTs::None
        );
    }
}
