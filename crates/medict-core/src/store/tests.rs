use super::*;

fn settings(enabled: bool, encrypt: bool) -> RecordingStoreSettings {
    RecordingStoreSettings {
        enabled,
        encrypt,
        retention_days: 30,
        ..RecordingStoreSettings::default()
    }
}

fn store(dir: &Path, enabled: bool, encrypt: bool) -> DictationStore {
    DictationStore::open(
        dir,
        move || settings(enabled, encrypt),
        |e| panic!("store write failed: {e:#}"),
    )
}

fn record(started_at: DateTime<Utc>) -> DictationRecord {
    DictationRecord {
        id: Uuid::new_v4(),
        started_at,
        ended_at: started_at + TimeDelta::seconds(2),
        profile_id: "general".into(),
        model_id: "parakeet".into(),
        language: Some("es".into()),
        audio: AudioRef::default(),
        raw_text: "tome cinco miligramos".into(),
        inserted_text: "Tome 5 mg".into(),
        words: vec![WordTiming {
            text: "tome".into(),
            t0_ms: 0,
            t1_ms: 400,
            p: Some(0.9),
        }],
        raw_to_inserted: crate::text::trace("tome cinco miligramos", "Tome 5 mg"),
        target: Some(TargetInfo {
            process_name: "RIS.exe".into(),
        }),
        insertion: None,
        status: RecordStatus::Fresh,
        for_training: false,
    }
}

fn round_trip(encrypt: bool) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = store(tmp.path(), true, encrypt);
    let rec = record(Utc::now());
    let samples: Vec<f32> = (0..1600)
        .map(|i| ((i % 100) as f32 / 100.0) - 0.5)
        .collect();
    store.save(rec.clone(), samples.clone());
    store.flush();

    let got = store.get(rec.id).expect("get").expect("stored");
    let expect_encrypted = encrypt && crypto::available();
    assert_eq!(got.audio.encrypted, expect_encrypted);
    assert!(got.audio.path.ends_with(if expect_encrypted {
        ".wav.dpapi"
    } else {
        ".wav"
    }));
    // Millisecond precision on disk.
    assert_eq!(
        got.started_at.timestamp_millis(),
        rec.started_at.timestamp_millis()
    );
    assert_eq!(
        DictationRecord {
            audio: got.audio.clone(),
            started_at: rec.started_at,
            ended_at: rec.ended_at,
            ..got.clone()
        },
        DictationRecord {
            audio: got.audio.clone(),
            ..rec.clone()
        }
    );

    let audio = store.audio(rec.id).expect("audio");
    assert_eq!(audio.len(), samples.len());
    assert!(audio
        .iter()
        .zip(&samples)
        .all(|(a, b)| (a - b).abs() < 1e-3));

    assert_eq!(store.recent(10).expect("recent").len(), 1);
    assert_eq!(store.find_by_target("RIS.exe", 10).expect("find").len(), 1);
    assert!(store
        .find_by_target("other.exe", 10)
        .expect("find")
        .is_empty());

    if expect_encrypted {
        // Neither the text nor the audio is readable on disk.
        let raw_index = std::fs::read(tmp.path().join("dictations/index.sqlite")).expect("index");
        assert!(!raw_index.windows(9).any(|w| w == b"miligramo"));
        let file = std::fs::read(tmp.path().join("dictations").join(&got.audio.path)).expect("wav");
        assert!(!file.starts_with(b"RIFF"));
    }

    store.delete_all().expect("delete all");
    assert!(!tmp.path().join("dictations").exists());
    assert!(store.get(rec.id).expect("get").is_none());
}

#[test]
fn round_trip_plain() {
    round_trip(false);
}

#[test]
fn round_trip_encrypted() {
    round_trip(true);
}

#[test]
fn disabled_store_writes_nothing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = store(tmp.path(), false, true);
    store.save(record(Utc::now()), vec![0.0; 160]);
    store.flush();
    assert_eq!(store.purge_expired(Utc::now()).expect("purge"), 0);
    assert!(!tmp.path().join("dictations").exists());
    assert!(store.recent(10).expect("recent").is_empty());
}

#[test]
fn purge_deletes_only_expired_dictations() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = store(tmp.path(), true, false);
    let now = Utc::now();
    let old = record(now - TimeDelta::days(31));
    let fresh = record(now - TimeDelta::days(29));
    store.save(old.clone(), vec![0.0; 160]);
    store.save(fresh.clone(), vec![0.0; 160]);
    store.flush();
    let old_audio = tmp
        .path()
        .join("dictations")
        .join(store.get(old.id).expect("get").expect("old").audio.path);
    assert!(old_audio.exists());

    assert_eq!(store.purge_expired(now).expect("purge"), 1);
    assert!(store.get(old.id).expect("get").is_none());
    assert!(!old_audio.exists());
    assert!(store.get(fresh.id).expect("get").is_some());
}

#[test]
fn status_and_draft_round_trip() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = store(tmp.path(), true, true);
    let rec = record(Utc::now());
    store.save(rec.clone(), vec![0.0; 160]);
    store.mark_reviewed(rec.id, "Tome 5 mg al día");
    store.save_draft(b"draft".to_vec());
    store.flush();
    let got = store.get(rec.id).expect("get").expect("stored");
    assert_eq!(
        got.status,
        RecordStatus::Reviewed {
            final_text: "Tome 5 mg al día".into()
        }
    );
    assert_eq!(store.load_draft().expect("draft"), Some(b"draft".to_vec()));
    store.clear_draft();
    store.flush();
    assert_eq!(store.load_draft().expect("draft"), None);
}

#[test]
fn time_at_follows_the_trace_to_the_word() {
    let mut rec = record(Utc::now());
    rec.raw_text = "tome cinco miligramos al día".into();
    rec.inserted_text = "Tome 5 mg al día".into();
    rec.raw_to_inserted = crate::text::trace(&rec.raw_text, &rec.inserted_text);
    let w = |text: &str, t0: i64| WordTiming {
        text: format!(" {text}"),
        t0_ms: t0,
        t1_ms: t0 + 300,
        p: None,
    };
    rec.words = vec![
        w("tome", 0),
        w("cinco", 400),
        w("miligramos", 800),
        w("al", 1500),
        w("día", 1700),
    ];
    assert_eq!(rec.time_at(0), 0);
    // "5 mg" came from "cinco miligramos": its start plays from "cinco".
    assert_eq!(rec.time_at(5), 400);
    // "día" (byte 13 of the inserted text).
    assert_eq!(rec.time_at(13), 1700);
    rec.words.clear();
    assert_eq!(rec.time_at(13), 0);
}
