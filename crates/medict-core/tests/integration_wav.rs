//! End-to-end transcription of a WAV file with a real model.
//!
//! `transcribes_test_wav` is ignored by default; run it with
//! `MEDICT_TEST_MODEL=<model .gguf> MEDICT_TEST_WAV=<16 kHz mono wav>
//!  cargo test -p medict-core --no-default-features --test integration_wav -- --ignored`
//! `MEDICT_TEST_PACKS=radiology` (comma separated) turns vocabulary packs on.
//!
//! This test runs without libtest (`harness = false`): the engine runs
//! transcribe.cpp in a worker process launched from the current executable,
//! so this binary must also act as that worker. `main` hands a worker
//! invocation to the engine and otherwise runs the test, honouring
//! `--ignored`/`--include-ignored` and a name filter like libtest does.

use medict_core::engine::{is_worker_invocation, run_worker, EngineSupervisor};
use medict_core::models::ModelManager;
use medict_core::transcription::{transcribe_gpu_disabled_for_host, TranscriptionManager};
use medict_core::{Host, Paths, ProfileStore, SettingsStore};
use std::path::PathBuf;
use std::sync::Arc;

fn env_path(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("set {name}")))
}

fn read_wav(path: &std::path::Path) -> Vec<f32> {
    let reader = hound::WavReader::open(path).expect("open wav");
    let spec = reader.spec();
    assert_eq!(spec.sample_rate, 16_000, "the WAV must be 16 kHz");
    assert_eq!(spec.channels, 1, "the WAV must be mono");
    match spec.sample_format {
        hound::SampleFormat::Int => reader
            .into_samples::<i16>()
            .map(|s| s.map(|v| v as f32 / i16::MAX as f32))
            .collect::<Result<_, _>>()
            .expect("read wav"),
        hound::SampleFormat::Float => reader
            .into_samples::<f32>()
            .collect::<Result<_, _>>()
            .expect("read wav"),
    }
}

/// Puts the model in a fresh models dir, loads it through the
/// TranscriptionManager and transcribes the WAV in batch.
fn transcribes_test_wav() {
    let model = env_path("MEDICT_TEST_MODEL");
    let wav = env_path("MEDICT_TEST_WAV");

    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::in_dir(tmp.path());
    std::fs::create_dir_all(&paths.models_dir).unwrap();
    let file_name = model.file_name().expect("model file name").to_owned();
    let placed = paths.models_dir.join(&file_name);
    if std::fs::hard_link(&model, &placed).is_err() {
        std::fs::copy(&model, &placed).expect("copy model into the models dir");
    }

    let (host, _events) = Host::new(paths);
    let settings = SettingsStore::load(&host);
    let profiles = ProfileStore::load(&host);
    if let Ok(packs) = std::env::var("MEDICT_TEST_PACKS") {
        profiles
            .update("general", |p| {
                p.packs = packs.split(',').map(str::to_owned).collect();
            })
            .expect("turn the packs on");
    }
    let models = Arc::new(ModelManager::new(host.clone(), settings.clone()).unwrap());
    let model_id = models
        .get_available_models()
        .into_iter()
        .find(|m| m.is_downloaded && *m.filename == *file_name.to_string_lossy())
        .map(|m| m.id)
        .expect("the model is discovered in the models dir");

    let engine = Arc::new(EngineSupervisor::new(!transcribe_gpu_disabled_for_host()));
    let tm = TranscriptionManager::new(host, settings, profiles, models, engine).unwrap();
    tm.load_model(&model_id).expect("load model");
    assert_eq!(tm.get_current_model().as_deref(), Some(model_id.as_str()));

    let pcm = read_wav(&wav);
    let started = std::time::Instant::now();
    let text = tm.transcribe(pcm.clone()).expect("transcribe");
    println!("batch transcript: {text}");
    // Loading warms the model up, so the first run should match the rest.
    print!("batch ms: {}", started.elapsed().as_millis());
    for _ in 0..3 {
        let started = std::time::Instant::now();
        tm.transcribe(pcm.clone()).expect("transcribe");
        print!(" {}", started.elapsed().as_millis());
    }
    println!(" ({:.2} s of audio)", pcm.len() as f32 / 16_000.0);
    assert!(!text.trim().is_empty(), "the transcript is empty");

    // A dictation: the live decode the model calls for (stream or chunks),
    // fed through the router as the recorder would, then finalized.
    tm.start_stream();
    let router = tm.stream_router();
    for frame in pcm.chunks(512) {
        router.feed(frame);
    }
    let live = tm.transcribe_recording(pcm).expect("transcribe recording");
    println!("live transcript: {} ({:?})", live.text, live.language);
    assert!(!live.text.trim().is_empty(), "the live transcript is empty");

    tm.unload_model().unwrap();
    assert!(!tm.is_model_loaded());
}

fn main() {
    if is_worker_invocation() {
        std::process::exit(run_worker());
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let ignored = args
        .iter()
        .any(|a| a == "--ignored" || a == "--include-ignored");
    let filter = args.iter().find(|a| !a.starts_with('-'));
    let name = "transcribes_test_wav";
    if filter.is_some_and(|f| !name.contains(f.as_str())) {
        println!("running 0 tests");
        return;
    }
    if !ignored {
        println!("test {name} ... ignored (needs MEDICT_TEST_MODEL and MEDICT_TEST_WAV; run with --ignored)");
        return;
    }
    transcribes_test_wav();
    println!("test {name} ... ok");
}
