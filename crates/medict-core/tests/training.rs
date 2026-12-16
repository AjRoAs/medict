//! Training runs through `Core`: cancelling, failing and crashing (no model
//! needed), and (ignored by default) training a real model end to end:
//! `MEDICT_TEST_MODEL=<trainable .gguf> MEDICT_TEST_SPEECH=<dir>
//!  cargo test --release -p medict-core --no-default-features --test training -- --ignored`
//! `<dir>` holds `train.tsv` and `held.tsv`, with lines of
//! `<wav relative to dir>\t<what is said>\t<language>` (16 kHz mono).
//!
//! Runs without libtest (`harness = false`): the engine launches its workers
//! from the current executable, so this binary must also act as one.

use chrono::Utc;
use crossbeam_channel::Receiver;
use medict_core::engine::{is_worker_invocation, run_worker, EngineSupervisor};
use medict_core::models::ModelManager;
use medict_core::store::{
    AudioRef, DictationRecord, DictationStore, RecordStatus, Uuid, WordTiming,
};
use medict_core::training::{TrainingPhase, TrainingStatus};
use medict_core::transcription::{transcribe_gpu_disabled_for_host, TranscriptionManager};
use medict_core::{
    Core, CoreConfig, CoreEvent, Host, InlineMainThread, NoticeCode, Paths, ProfileStore,
    SettingsStore,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use transcribe_core::gguf::{GgufWriter, MetaValue};

fn record(id: u128, model_id: &str, raw: &str, words: Vec<WordTiming>) -> DictationRecord {
    DictationRecord {
        id: Uuid::from_u128(id),
        started_at: Utc::now(),
        ended_at: Utc::now(),
        profile_id: "general".into(),
        model_id: model_id.into(),
        language: Some("es".into()),
        audio: AudioRef::default(),
        raw_text: raw.into(),
        inserted_text: raw.into(),
        words,
        raw_to_inserted: medict_core::text::trace(raw, raw),
        target: None,
        insertion: None,
        status: RecordStatus::Fresh,
        for_training: false,
    }
}

/// Stores dictations, each with its reviewed final text.
fn seed(dir: &Path, dictations: Vec<(DictationRecord, Vec<f32>, String)>) {
    let store = DictationStore::open(
        dir,
        || medict_core::RecordingStoreSettings {
            enabled: true,
            ..Default::default()
        },
        |e| panic!("store write failed: {e:#}"),
    );
    for (rec, samples, said) in dictations {
        let id = rec.id;
        store.save(rec, samples);
        store.mark_reviewed(id, said);
    }
    store.flush();
}

fn start_core(dir: &Path) -> (Core, Receiver<CoreEvent>) {
    let (core, events) = Core::start(CoreConfig {
        paths: Paths::in_dir(dir),
        main_thread: Arc::new(InlineMainThread),
        gpu_allowed: false,
    })
    .expect("core starts");
    core.update_settings(|s| s.recording_store.enabled = true)
        .expect("settings");
    (core, events)
}

/// The next training news `want` accepts, and every event until then.
fn wait_training(
    events: &Receiver<CoreEvent>,
    timeout: Duration,
    want: impl Fn(&TrainingStatus) -> bool,
) -> (TrainingStatus, Vec<CoreEvent>) {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    loop {
        match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(CoreEvent::Training(status)) if want(&status) => return (status, seen),
            Ok(e) => seen.push(e),
            Err(_) => panic!("timed out; saw {seen:?}"),
        }
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).map_or_else(|_| Vec::new(), |d| d.flatten().map(|e| e.path()).collect())
}

/// What ends a run early leaves nothing behind and the app working.
fn a_run_can_be_cancelled_fail_or_crash() {
    const MODEL: &str = "tiny-canary";
    let tmp = tempfile::tempdir().expect("tempdir");
    std::env::set_var("HF_HOME", tmp.path().join("hf"));
    let paths = Paths::in_dir(tmp.path());
    std::fs::create_dir_all(&paths.models_dir).expect("models dir");
    GgufWriter::new()
        .meta(
            "general.architecture",
            MetaValue::String("canary".to_string()),
        )
        .tensor_f32("x", &[1], &[0.0])
        .write(&paths.models_dir.join(format!("{MODEL}.gguf")))
        .expect("model");
    let dictations = |n: u128| {
        (0..n)
            .map(|i| {
                (
                    record(i, MODEL, "nódulo ecogénico", Vec::new()),
                    vec![0.0; 16_000],
                    "nódulo hipoecogénico".to_string(),
                )
            })
            .collect()
    };
    let (core, events) = start_core(tmp.path());
    assert!(core
        .models()
        .iter()
        .any(|m| m.id == MODEL && m.supports_lora_training()));

    seed(tmp.path(), dictations(10));
    assert!(core.start_training(MODEL).is_err(), "too few dictations");
    seed(
        tmp.path(),
        dictations(30).into_iter().skip(10).collect::<Vec<_>>(),
    );
    let counts = core.training_counts(MODEL).expect("counts");
    assert_eq!((counts.train, counts.held_out), (24, 6));
    core.update_settings(|s| s.recording_store.enabled = false)
        .expect("settings");
    assert!(core.start_training(MODEL).is_err(), "the store is off");
    core.update_settings(|s| s.recording_store.enabled = true)
        .expect("settings");

    let secs = Duration::from_secs;
    #[cfg(debug_assertions)]
    {
        // Stuck loading the model: only killing the process ends it.
        std::env::set_var("MEDICT_WORKER_FAULT", "hang@load");
        core.start_training(MODEL).expect("start");
        wait_training(
            &events,
            secs(60),
            |s| matches!(s, TrainingStatus::Running(p) if p.phase == TrainingPhase::MeasuringBefore),
        );
        assert!(core.start_training(MODEL).is_err(), "one run at a time");
        assert!(core.delete_model(MODEL).is_err(), "the model is in use");
        std::thread::sleep(secs(1));
        assert!(core.training().is_some(), "still running");
        core.cancel_training();
        let (status, seen) = wait_training(&events, secs(10), |s| {
            !matches!(s, TrainingStatus::Running(_))
        });
        assert_eq!(status, TrainingStatus::Cancelled);
        assert!(!seen.iter().any(|e| matches!(e, CoreEvent::Notice(_))));
        assert_eq!(core.training(), None);

        std::env::set_var("MEDICT_WORKER_FAULT", "segv@load");
        fails(&core, &events, MODEL);
        std::env::remove_var("MEDICT_WORKER_FAULT");
    }

    // Cancelled at once, maybe before its process exists.
    core.start_training(MODEL).expect("start");
    core.cancel_training();
    let (status, _) = wait_training(&events, secs(30), |s| {
        !matches!(s, TrainingStatus::Running(_))
    });
    assert_eq!(status, TrainingStatus::Cancelled);

    // The model is no real one.
    fails(&core, &events, MODEL);

    assert!(core.adapters().is_empty());
    assert_eq!(files(&tmp.path().join("adapters")), Vec::<PathBuf>::new());
    core.delete_dictations().expect("delete");
    assert!(core.start_training(MODEL).is_err(), "nothing left");
    core.shutdown();
}

fn fails(core: &Core, events: &Receiver<CoreEvent>, model: &str) {
    core.start_training(model).expect("start");
    let (status, seen) = wait_training(events, Duration::from_secs(60), |s| {
        !matches!(s, TrainingStatus::Running(_))
    });
    assert_eq!(status, TrainingStatus::Failed);
    let detail = seen.iter().find_map(|e| match e {
        CoreEvent::Notice(n) if n.code == NoticeCode::TrainingFailed => n.detail.clone(),
        _ => None,
    });
    let detail = detail.expect("a notice says why");
    assert!(!detail.contains("nódulo"), "no dictated text in {detail:?}");
}

struct Clip {
    said: String,
    samples: Vec<f32>,
}

fn clips(dir: &Path, list: &str) -> Vec<Clip> {
    std::fs::read_to_string(dir.join(list))
        .expect("clip list")
        .lines()
        .map(|line| {
            let mut fields = line.split('\t');
            let wav = dir.join(fields.next().expect("wav").replace('\\', "/"));
            Clip {
                said: fields.next().expect("text").to_string(),
                samples: hound::WavReader::open(&wav)
                    .expect("open wav")
                    .into_samples::<i16>()
                    .map(|s| f32::from(s.expect("read wav")) / f32::from(i16::MAX))
                    .collect(),
            }
        })
        .collect()
}

/// medict's own dictation path (default backend, GPU included) over `dir`.
fn dictation(dir: &Path) -> (TranscriptionManager, String, Receiver<CoreEvent>) {
    let (host, events) = Host::new(Paths::in_dir(dir));
    let settings = SettingsStore::load(&host);
    let profiles = ProfileStore::load(&host);
    let models = Arc::new(ModelManager::new(host.clone(), settings.clone()).expect("models"));
    let id = models
        .get_available_models()
        .into_iter()
        .find(|m| m.is_downloaded)
        .expect("the model")
        .id;
    let engine = Arc::new(EngineSupervisor::new(!transcribe_gpu_disabled_for_host()));
    let tm = TranscriptionManager::new(host, settings, profiles, models, engine).expect("tm");
    (tm, id, events)
}

fn errors(said: &str, text: &str) -> usize {
    let words = |t: &str| {
        t.to_lowercase()
            .split_whitespace()
            .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string())
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
    };
    strsim::generic_levenshtein(&words(said), &words(text))
}

fn trains_a_real_model() {
    let env =
        |name: &str| PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("set {name}")));
    let (model, speech) = (env("MEDICT_TEST_MODEL"), env("MEDICT_TEST_SPEECH"));
    let tmp = tempfile::tempdir().expect("tempdir");
    std::env::set_var("HF_HOME", tmp.path().join("hf"));
    let paths = Paths::in_dir(tmp.path());
    std::fs::create_dir_all(&paths.models_dir).expect("models dir");
    let placed = paths.models_dir.join(model.file_name().expect("file name"));
    if std::fs::hard_link(&model, &placed).is_err() {
        std::fs::copy(&model, &placed).expect("copy the model");
    }
    let (host, _) = Host::new(Paths::in_dir(tmp.path()));
    SettingsStore::load(&host)
        .update(|s| s.language = "es".into())
        .expect("language");

    let (train, held) = (clips(&speech, "train.tsv"), clips(&speech, "held.tsv"));
    let (tm, id, _events) = dictation(tmp.path());
    tm.load_model(&id).expect("load");
    println!("dictating on {:?}", tm.current_backend());
    let transcribe_all = |tm: &TranscriptionManager| -> Vec<String> {
        held.iter()
            .map(|c| tm.transcribe(c.samples.clone()).expect("transcribe"))
            .collect()
    };
    let total = |texts: &[String]| -> usize {
        held.iter()
            .zip(texts)
            .map(|(c, t)| errors(&c.said, t))
            .sum()
    };
    let before = transcribe_all(&tm);

    // The user dictated every clip and corrected it. One dictation in five
    // (ids divisible by 5) is held out.
    let ids = |held_out: bool| (1u128..).filter(move |i| (i % 5 == 0) == held_out);
    let dictations = train
        .iter()
        .zip(ids(false))
        .chain(held.iter().zip(ids(true)))
        .map(|(c, n)| {
            let t = tm
                .transcribe_recording(c.samples.clone())
                .expect("transcribe");
            (
                record(n, &id, &t.text, t.words),
                c.samples.clone(),
                c.said.clone(),
            )
        })
        .collect();
    seed(tmp.path(), dictations);

    let (core, events) = start_core(tmp.path());
    println!("{:?}", core.training_counts(&id).expect("counts"));
    let started = Instant::now();
    core.start_training(&id).expect("start");
    wait_training(
        &events,
        Duration::from_secs(1800),
        |s| matches!(s, TrainingStatus::Running(p) if p.phase == TrainingPhase::Training && p.done > 0),
    );
    // Dictation goes on meanwhile.
    let meanwhile = Instant::now();
    assert_eq!(total(&transcribe_all(&tm)), total(&before));
    println!(
        "held-out clips dictated during training in {:?}",
        meanwhile.elapsed()
    );
    let (status, _) = wait_training(&events, Duration::from_secs(4 * 3600), |s| {
        !matches!(s, TrainingStatus::Running(_))
    });
    let TrainingStatus::Finished(adapter) = status else {
        panic!("{status:?}");
    };
    println!("trained in {:?}: {adapter:?}", started.elapsed());
    assert!(adapter.improves() && adapter.enabled);

    // Dictation uses the adapter from the next load on, and can go back.
    tm.load_model(&id).expect("load with the adapter");
    let with_adapter = transcribe_all(&tm);
    println!("with the adapter on {:?}", tm.current_backend());
    for ((c, b), a) in held.iter().zip(&before).zip(&with_adapter) {
        println!("said:   {}\nbefore: {b}\nafter:  {a}", c.said);
    }
    println!("errors: {} -> {}", total(&before), total(&with_adapter));
    assert!(total(&with_adapter) < total(&before));
    core.set_adapter_enabled(&adapter.id, false).expect("off");
    tm.load_model(&id).expect("load without the adapter");
    assert_eq!(transcribe_all(&tm), before);

    // A second run is judged against the adapter in use, not the bare model.
    core.set_adapter_enabled(&adapter.id, true).expect("on");
    core.start_training(&id).expect("start again");
    let (status, _) = wait_training(&events, Duration::from_secs(4 * 3600), |s| {
        !matches!(s, TrainingStatus::Running(_))
    });
    let TrainingStatus::Finished(second) = status else {
        panic!("{status:?}");
    };
    println!("second run: {second:?}");
    assert_eq!(second.errors_before, adapter.errors_after);
    let in_use = core.adapters().into_iter().find(|a| a.enabled);
    let best = if second.improves() { &second } else { &adapter };
    assert_eq!(in_use.map(|a| a.id), Some(best.id.clone()));

    // Deleting works while dictation has the adapter loaded.
    tm.load_model(&id).expect("load with the adapter");
    core.delete_adapter(&adapter.id).expect("delete");
    core.delete_adapter(&second.id).expect("delete");
    assert_eq!(files(&tmp.path().join("adapters")), Vec::<PathBuf>::new());
    tm.unload_model().expect("unload");
    core.shutdown();
}

fn main() {
    if is_worker_invocation() {
        std::process::exit(run_worker());
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let only_ignored = args.iter().any(|a| a == "--ignored");
    let all = args.iter().any(|a| a == "--include-ignored");
    let filter = args.iter().find(|a| !a.starts_with('-'));
    let tests: [(&str, bool, fn()); 2] = [
        (
            "a_run_can_be_cancelled_fail_or_crash",
            false,
            a_run_can_be_cancelled_fail_or_crash,
        ),
        ("trains_a_real_model", true, trains_a_real_model),
    ];
    for (name, ignored, test) in tests {
        if filter.is_some_and(|f| !name.contains(f.as_str())) {
            continue;
        }
        if !all && ignored != only_ignored {
            println!("test {name} ... ignored");
            continue;
        }
        test();
        println!("test {name} ... ok");
    }
}
