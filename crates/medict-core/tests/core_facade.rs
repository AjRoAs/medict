//! `Core` started for real in a temporary folder (no model, no microphone),
//! and (ignored by default) a dictation run through a real model:
//! `MEDICT_TEST_WAV=<16 kHz mono wav> [MEDICT_TEST_MODEL_ID=<catalog id>]
//!  cargo test -p medict-core --no-default-features --test core_facade -- --ignored`
//! (the model must already be in the Hugging Face cache).
//!
//! Runs without libtest (`harness = false`): `Core::start` lists the compute
//! devices through a short-lived engine worker launched from the current
//! executable, so this binary must also act as that worker.

use crossbeam_channel::Receiver;
use medict_core::dictation::{active_profile, Dictation, DictationError, Pipeline};
use medict_core::engine::{is_worker_invocation, run_worker, EngineSupervisor};
use medict_core::models::ModelManager;
use medict_core::transcription::{transcribe_gpu_disabled_for_host, TranscriptionManager};
use medict_core::{
    Activation, Core, CoreConfig, CoreEvent, DictationInput, DictationState, Host,
    InlineMainThread, InputSource, Notice, NoticeCode, NoticeLevel, Paths, Profile, ProfileStore,
    SettingsStore, StreamingOutput,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn wait_for(rx: &Receiver<CoreEvent>, want: impl Fn(&CoreEvent) -> bool) -> Vec<CoreEvent> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(e) => {
                let done = want(&e);
                seen.push(e);
                if done {
                    return seen;
                }
            }
            Err(_) => panic!("timed out; saw {seen:?}"),
        }
    }
}

fn core_facade_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    // Hermetic: no model from the user's Hugging Face cache, so nothing is
    // auto-selected, loaded or recorded.
    std::env::set_var("HF_HOME", tmp.path().join("hf"));
    {
        // From when the language was a setting of the computer.
        let (host, _rx) = Host::new(Paths::in_dir(tmp.path()));
        SettingsStore::load(&host)
            .update(|s| s.language = "en".into())
            .unwrap();
        let mut auto = Profile::general();
        auto.id = "auto".into();
        auto.language = "auto".into();
        ProfileStore::load(&host).save(auto).unwrap();
    }
    let (core, rx) = Core::start(CoreConfig {
        paths: Paths::in_dir(tmp.path()),
        main_thread: Arc::new(InlineMainThread),
        gpu_allowed: false,
    })
    .expect("core starts");
    let language = |id: &str| {
        let p = core.profiles().into_iter().find(|p| p.id == id);
        p.expect("profile").language
    };
    assert_eq!(language("auto"), "en", "keeps the one it was getting");
    assert_eq!(language("general"), "es");
    assert_eq!(core.settings().language, "auto");
    core.delete_profile("auto").unwrap();

    // Profiles.
    assert!(core.profiles().iter().any(|p| p.id == "general"));
    let mut cardio = Profile::general();
    cardio.id = "cardio".into();
    cardio.name = "Cardiología".into();
    core.save_profile(cardio).unwrap();
    core.set_active_profile("cardio").unwrap();
    assert_eq!(core.settings().active_profile, "cardio");
    assert_eq!(core.active_profile().id, "cardio");
    assert!(core.set_active_profile("missing").is_err());
    // The one who arrives finds their settings, not those of the one who left.
    core.update_settings(|s| {
        s.microphone = Some("SpeechMike".into());
        s.activation = Activation::Hold;
        s.dark_mode = true;
    })
    .unwrap();
    core.set_active_profile("general").unwrap();
    let general = core.settings();
    assert_eq!(general.microphone, None);
    assert_ne!(general.activation, Activation::Hold);
    assert!(general.dark_mode, "of the computer, not of the person");
    core.set_active_profile("cardio").unwrap();
    assert_eq!(core.settings().microphone.as_deref(), Some("SpeechMike"));
    assert_eq!(core.settings().activation, Activation::Hold);

    // Modes, and a notepad mode that follows its new name.
    core.update_profile("cardio", |p| p.add_mode("Informes"))
        .unwrap();
    core.update_settings(|s| s.notepad.mode = Some("Informes".into()))
        .unwrap();
    core.rename_mode("Notas").unwrap();
    assert_eq!(core.settings().notepad.mode.as_deref(), Some("Notas"));
    assert!(core.rename_mode("General").is_err(), "taken");
    core.set_mode("General").unwrap();
    assert_eq!(core.active_profile().mode, "General");
    assert!(core.set_mode("Informes").is_err());

    // Deleting the active profile makes the fallback active, saved.
    while rx.try_recv().is_ok() {}
    core.delete_profile("cardio").unwrap();
    assert_eq!(core.settings().active_profile, "general");
    assert_eq!(core.active_profile().id, "general");
    wait_for(&rx, |e| *e == CoreEvent::SettingsChanged);
    assert!(
        core.delete_profile("general").is_err(),
        "the last profile stays"
    );

    // Settings.
    core.update_settings(|s| s.streaming_output = StreamingOutput::Progressive)
        .unwrap();
    assert_eq!(
        core.settings().streaming_output,
        StreamingOutput::Progressive
    );
    wait_for(&rx, |e| *e == CoreEvent::SettingsChanged);

    // A change made by someone else while update_settings runs (a dictation
    // device switching the profile) is kept, in memory and on disk.
    let mut neuro = Profile::general();
    neuro.id = "neuro".into();
    neuro.name = "Neurología".into();
    core.save_profile(neuro).unwrap();
    core.update_settings(|s| {
        s.start_hidden = true;
        core.set_active_profile("neuro").unwrap();
    })
    .unwrap();
    let now = core.settings();
    assert!(now.start_hidden);
    assert_eq!(now.active_profile, "neuro", "the concurrent change is kept");
    let (disk_host, _disk_rx) = Host::new(Paths::in_dir(tmp.path()));
    let on_disk = SettingsStore::load(&disk_host).get();
    assert!(on_disk.start_hidden);
    assert_eq!(on_disk.active_profile, "neuro");

    // Models: the catalog is listed, nothing is loaded.
    assert!(!core.models().is_empty());
    assert_eq!(core.loaded_model(), None);
    assert!(core.select_model("no-such-model").is_err());
    // A model change through update_settings gets select_model's checks:
    // a model that isn't downloaded is refused and nothing changes.
    let not_downloaded = core
        .models()
        .into_iter()
        .find(|m| !m.is_downloaded)
        .expect("a catalog model")
        .id;
    let before = core.settings();
    let err = core
        .update_settings(|s| {
            s.model = Some(not_downloaded.clone());
            s.language = "en".into();
        })
        .unwrap_err();
    assert!(err.to_string().contains("not downloaded"), "{err}");
    assert_eq!(core.settings(), before, "settings unchanged on failure");

    // A dictation without a model: a notice, back to idle, no panic.
    core.input(DictationInput::Toggle(InputSource::Cli));
    let events = wait_for(&rx, |e| *e == CoreEvent::State(DictationState::Idle));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, CoreEvent::Notice(n) if n.code == NoticeCode::NoModelSelected)),
        "{events:?}"
    );

    // Disabled: nothing starts a dictation until it is enabled again.
    while rx.try_recv().is_ok() {}
    core.set_enabled(false);
    wait_for(&rx, |e| *e == CoreEvent::EnabledChanged(false));
    core.input(DictationInput::Toggle(InputSource::Cli));
    core.input(DictationInput::Press(InputSource::Keyboard));
    core.set_enabled(true);
    let events = wait_for(&rx, |e| *e == CoreEvent::EnabledChanged(true));
    assert!(!events.iter().any(|e| matches!(e, CoreEvent::Notice(_))));
    core.input(DictationInput::Toggle(InputSource::Cli));
    wait_for(
        &rx,
        |e| matches!(e, CoreEvent::Notice(n) if n.code == NoticeCode::NoModelSelected),
    );
    wait_for(&rx, |e| *e == CoreEvent::State(DictationState::Idle));

    // App-raised notices go out as events.
    core.notice(Notice::new(NoticeCode::DeviceDisconnected).with_detail("d1"));
    let events = wait_for(&rx, |e| matches!(e, CoreEvent::Notice(_)));
    match events.last() {
        Some(CoreEvent::Notice(n)) => {
            assert_eq!(n.code, NoticeCode::DeviceDisconnected);
            assert_eq!(n.level, NoticeLevel::Error);
        }
        other => panic!("{other:?}"),
    }

    core.shutdown();
}

/// An invalid stored shortcut must not stop the app: a notice, and a later
/// valid change brings the shortcut up.
fn invalid_stored_shortcut_still_starts() {
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var("HF_HOME", tmp.path().join("hf"));
    std::fs::write(tmp.path().join("settings.json"), r#"{"shortcut": "ctrl+"}"#).unwrap();
    let (core, rx) = Core::start(CoreConfig {
        paths: Paths::in_dir(tmp.path()),
        main_thread: Arc::new(InlineMainThread),
        gpu_allowed: false,
    })
    .expect("core starts despite the shortcut");
    assert_eq!(core.settings().shortcut, "ctrl+");
    let events = wait_for(
        &rx,
        |e| matches!(e, CoreEvent::Notice(n) if n.code == NoticeCode::ShortcutUnavailable),
    );
    match events.last() {
        Some(CoreEvent::Notice(n)) => {
            assert_eq!(n.level, NoticeLevel::Warning);
            assert!(n.detail.as_deref().unwrap_or("").contains("ctrl+"));
        }
        other => panic!("{other:?}"),
    }
    // A bad new shortcut is refused and nothing changes.
    let before = core.settings();
    assert!(core
        .update_settings(|s| s.shortcut = "ctrl+nosuchkey".into())
        .is_err());
    assert!(core.update_settings(|s| s.shortcut = "".into()).is_err());
    assert_eq!(core.settings(), before);
    core.shutdown();
}

/// Deleting the selected model clears the selection (saved, with
/// `SettingsChanged`), like the original's delete command.
fn deleting_the_selected_model_clears_it() {
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var("HF_HOME", tmp.path().join("hf"));
    // A "downloaded" Whisper Small: startup auto-selects it (its load fails,
    // the file isn't a model).
    std::fs::create_dir_all(tmp.path().join("models")).unwrap();
    std::fs::write(tmp.path().join("models/ggml-small.bin"), b"not a model").unwrap();
    let (core, rx) = Core::start(CoreConfig {
        paths: Paths::in_dir(tmp.path()),
        main_thread: Arc::new(InlineMainThread),
        gpu_allowed: false,
    })
    .expect("core starts");
    assert_eq!(core.settings().model.as_deref(), Some("small"));
    // Let the startup load give up before deleting the file under it.
    wait_for(
        &rx,
        |e| matches!(e, CoreEvent::Notice(n) if n.code == NoticeCode::ModelLoadFailed),
    );
    while rx.try_recv().is_ok() {}

    core.delete_model("small").unwrap();
    assert!(!tmp.path().join("models/ggml-small.bin").exists());
    assert_eq!(core.settings().model, None, "the selection is cleared");
    wait_for(&rx, |e| *e == CoreEvent::SettingsChanged);
    let (disk_host, _disk_rx) = Host::new(Paths::in_dir(tmp.path()));
    assert_eq!(SettingsStore::load(&disk_host).get().model, None);
    core.shutdown();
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

/// A recording played from a WAV into the real transcription manager, with
/// pastes recorded instead of sent.
struct WavPipeline {
    tm: TranscriptionManager,
    pcm: Vec<f32>,
    feeder: Mutex<Option<std::thread::JoinHandle<()>>>,
    raw: Mutex<String>,
    pasted: Mutex<Vec<String>>,
}

impl Pipeline for WavPipeline {
    fn start(&self) -> Result<(), DictationError> {
        self.tm.start_stream();
        let router = self.tm.stream_router();
        let pcm = self.pcm.clone();
        // 100 ms frames at about 4x real time, as the recorder delivers them.
        *self.feeder.lock().unwrap() = Some(std::thread::spawn(move || {
            for frame in pcm.chunks(1600) {
                router.feed(frame);
                std::thread::sleep(Duration::from_millis(25));
            }
        }));
        Ok(())
    }

    fn stop(&self) -> Result<String, DictationError> {
        if let Some(feeder) = self.feeder.lock().unwrap().take() {
            feeder.join().unwrap();
        }
        let text = self
            .tm
            .transcribe_recording(self.pcm.clone())
            .map_err(|e| DictationError::Failed(format!("{e:#}")))?
            .text;
        *self.raw.lock().unwrap() = text.clone();
        Ok(text)
    }

    fn cancel(&self) {
        self.tm.cancel_stream();
    }

    fn paste(&self, text: &str) -> anyhow::Result<()> {
        self.pasted.lock().unwrap().push(text.to_string());
        Ok(())
    }

    fn copy_to_clipboard(&self, _text: &str) -> anyhow::Result<()> {
        panic!("nothing should go to the clipboard");
    }

    fn active_window_id(&self) -> Option<u64> {
        None
    }

    fn input_silent(&self) -> bool {
        false
    }
}

/// Progressive output with a chunked live decode: committed `LiveText`
/// arrives per chunk, is pasted as it commits, and everything pasted equals
/// the processed final text, with nothing twice.
fn progressive_dictation_with_a_real_model() {
    let wav = std::env::var_os("MEDICT_TEST_WAV").expect("set MEDICT_TEST_WAV");
    let model_id = std::env::var("MEDICT_TEST_MODEL_ID").unwrap_or_else(|_| {
        "handy-computer/canary-180m-flash-gguf/canary-180m-flash-Q8_0.gguf".into()
    });
    let tmp = tempfile::tempdir().unwrap();
    let mut paths = Paths::in_dir(tmp.path());
    paths.resources_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../medict-app/assets");
    let (host, rx) = Host::new(paths);
    let settings = SettingsStore::load(&host);
    settings
        .update(|s| {
            s.model = Some(model_id.clone());
            s.streaming_output = StreamingOutput::Progressive;
            s.chunking.target_secs = 5.0;
            s.chunking.min_secs = 2.0;
            s.chunking.max_secs = 8.0;
        })
        .unwrap();
    let profiles = ProfileStore::load(&host);
    let models = Arc::new(ModelManager::new(host.clone(), settings.clone()).unwrap());
    let engine = Arc::new(EngineSupervisor::new(!transcribe_gpu_disabled_for_host()));
    let tm = TranscriptionManager::new(
        host.clone(),
        settings.clone(),
        profiles.clone(),
        models,
        engine,
    )
    .unwrap();
    tm.load_model(&model_id).expect("load model");

    let pipeline = Arc::new(WavPipeline {
        tm: tm.clone(),
        pcm: read_wav(std::path::Path::new(&wav)),
        feeder: Mutex::new(None),
        raw: Mutex::new(String::new()),
        pasted: Mutex::new(Vec::new()),
    });
    let dictation = Dictation::new(
        host.clone(),
        settings.clone(),
        profiles.clone(),
        pipeline.clone(),
    );
    dictation.input(DictationInput::Toggle(InputSource::Cli));
    wait_for(&rx, |e| *e == CoreEvent::State(DictationState::Recording));
    // Let the whole recording play before stopping.
    while pipeline
        .feeder
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|f| !f.is_finished())
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    dictation.input(DictationInput::Toggle(InputSource::Cli));
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut events = Vec::new();
    let mut transcribing = false;
    loop {
        let e = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("dictation finished");
        transcribing |= e == CoreEvent::State(DictationState::Transcribing);
        let done = transcribing && e == CoreEvent::State(DictationState::Idle);
        events.push(e);
        if done {
            break;
        }
    }

    let committed: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::LiveText { committed, .. } => Some(committed.clone()),
            _ => None,
        })
        .collect();
    println!("live committed: {committed:?}");
    assert!(!committed.is_empty(), "the live decode sent no LiveText");
    let interim: Vec<&String> = events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::LiveText { tentative, .. } if !tentative.is_empty() => Some(tentative),
            _ => None,
        })
        .collect();
    println!("interim: {interim:?}");
    assert!(
        !interim.is_empty(),
        "no interim text before the first chunk"
    );
    for pair in committed.windows(2) {
        assert!(pair[1].starts_with(&pair[0]), "committed only grows");
    }
    let raw = pipeline.raw.lock().unwrap().clone();
    let pastes = pipeline.pasted.lock().unwrap().clone();
    println!("raw: {raw}");
    println!("pastes: {pastes:?}");
    let expected = medict_core::text::process(&raw, &active_profile(&settings.get(), &profiles));
    assert_eq!(pastes.concat(), expected);
    assert!(events.contains(&CoreEvent::Pasted { text: expected }));

    dictation.shutdown();
    tm.unload_model().unwrap();
}

fn main() {
    if is_worker_invocation() {
        std::process::exit(run_worker());
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let only_ignored = args.iter().any(|a| a == "--ignored");
    let include_ignored = args.iter().any(|a| a == "--include-ignored");
    let filter = args.iter().find(|a| !a.starts_with('-'));
    let selected = |name: &str| filter.is_none_or(|f| name.contains(f.as_str()));

    // The ignored test first: the round trip points HF_HOME at a temp dir.
    let e2e = "progressive_dictation_with_a_real_model";
    if selected(e2e) {
        if only_ignored || include_ignored {
            progressive_dictation_with_a_real_model();
            println!("test {e2e} ... ok");
        } else {
            println!("test {e2e} ... ignored (needs MEDICT_TEST_WAV; run with --ignored)");
        }
    }
    let name = "invalid_stored_shortcut_still_starts";
    if selected(name) && !only_ignored {
        invalid_stored_shortcut_still_starts();
        println!("test {name} ... ok");
    }
    let name = "deleting_the_selected_model_clears_it";
    if selected(name) && !only_ignored {
        deleting_the_selected_model_clears_it();
        println!("test {name} ... ok");
    }
    let name = "core_facade_round_trip";
    if selected(name) && !only_ignored {
        core_facade_round_trip();
        println!("test {name} ... ok");
    }
}
