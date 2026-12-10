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
            process_id: 4242,
            top_hwnd: Some(0x1001),
            control_hwnd: Some(0x2002),
            uia_runtime_id: Some(vec![42, 0x2002]),
            automation_id: "txtReport".into(),
            name: "Report".into(),
            class_name: "RichEdit20W".into(),
            control_type: 50004,
            backend: TargetBackend::Win32Edit,
        }),
        insertion: Some(Insertion {
            offset: 12,
            before: "Hallazgos:".into(),
            after: "Fin.".into(),
        }),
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
    let since = Utc::now() - TimeDelta::days(1);
    let target = rec.target.clone().expect("target");
    assert_eq!(
        store
            .find_by_target(&target, since, 10)
            .expect("find")
            .len(),
        1
    );
    // After a restart of the app: new handles, same automation id.
    let restarted = TargetInfo {
        process_id: 1,
        control_hwnd: Some(0x3003),
        uia_runtime_id: None,
        ..target.clone()
    };
    assert_eq!(
        store
            .find_by_target(&restarted, since, 10)
            .expect("find")
            .len(),
        1
    );
    let other_field = TargetInfo {
        automation_id: "txtNotes".into(),
        ..restarted.clone()
    };
    assert!(store
        .find_by_target(&other_field, since, 10)
        .expect("find")
        .is_empty());
    let other_app = TargetInfo {
        process_name: "other.exe".into(),
        ..target.clone()
    };
    assert!(store
        .find_by_target(&other_app, since, 10)
        .expect("find")
        .is_empty());
    assert!(store
        .find_by_target(&target, Utc::now() + TimeDelta::days(1), 10)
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
    let RecordStatus::Reviewed {
        final_text,
        corrections,
        reference,
    } = got.status
    else {
        panic!("not reviewed: {:?}", got.status);
    };
    assert_eq!(final_text, "Tome 5 mg al día");
    // "al día" added: editorial, so the reference stays the model's text.
    assert_eq!(corrections.len(), 1);
    assert_eq!(corrections[0].kind, CorrectionKind::Editorial);
    assert_eq!(reference.as_deref(), Some("tome cinco miligramos"));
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

#[test]
fn caret_in_an_edited_field_maps_to_the_word_time() {
    let mut rec = record(Utc::now());
    rec.raw_text = "tome cinco miligramos al día".into();
    rec.inserted_text = "Tome 5 mg al día".into();
    rec.raw_to_inserted = crate::text::trace(&rec.raw_text, &rec.inserted_text);
    rec.words = ["tome", "cinco", "miligramos", "al", "día"]
        .iter()
        .zip([0, 400, 800, 1500, 1700])
        .map(|(t, t0)| WordTiming {
            text: format!(" {t}"),
            t0_ms: t0,
            t1_ms: t0 + 300,
            p: None,
        })
        .collect();
    // The user typed before the dictation and fixed "mg" to "mg." after it.
    let field = "Tratamiento indicado:\r\nTome 5 mg. al día\r\nFirmado.";
    let found = crate::target::locate::locate(field, &rec.inserted_text, rec.insertion.as_ref())
        .expect("located");
    let caret = field.find("día").expect("día");
    assert!(found.contains(caret));
    assert_eq!(rec.time_at(found.to_inserted(caret)), 1700);
    let caret = field.find("5 mg").expect("5");
    assert_eq!(rec.time_at(found.to_inserted(caret)), 400);
}

#[test]
fn payload_from_before_the_control_identity_still_reads() {
    // Phase 1 wrote a target with only the process name.
    let old = r#"{"raw_text":"a","inserted_text":"A","words":[],"raw_to_inserted":[],
        "target":{"process_name":"RIS.exe"},"insertion":{"offset":3,"before":"x","after":""},
        "status":"Fresh"}"#;
    let p: Payload = serde_json::from_str(old).expect("old payload");
    let target = p.target.expect("target");
    assert_eq!(target.process_name, "RIS.exe");
    assert_eq!(target.backend, TargetBackend::Unknown);
    assert_eq!(target.control_hwnd, None);
    assert_eq!(p.insertion.expect("insertion").offset, 3);
}

#[test]
fn export_writes_manifest_audio_and_readme() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = store(tmp.path(), true, true);
    let reviewed = record(Utc::now());
    let fresh = record(Utc::now());
    store.save(reviewed.clone(), vec![0.25; 16_000]);
    store.save(fresh.clone(), vec![0.0; 8_000]);
    store.mark_reviewed(reviewed.id, "Tome 6 mg");
    store.flush();

    let out = tmp.path().join("export");
    let only_reviewed = store
        .export(&out, &ExportFilter::default())
        .expect("export");
    assert_eq!((only_reviewed.dictations, only_reviewed.examples), (1, 1));
    let all = store
        .export(
            &out,
            &ExportFilter {
                include_unreviewed: true,
                split_max_secs: Some(MAX_EXAMPLE_SECS),
                ..ExportFilter::default()
            },
        )
        .expect("export");
    assert_eq!(all.dictations, 2);
    assert!((all.seconds - 1.5).abs() < 1e-6);

    // Each export gets its own folder.
    assert_ne!(only_reviewed.dir, all.dir);
    let out = all.dir.clone();
    let manifest = std::fs::read_to_string(out.join("manifest.jsonl")).expect("manifest");
    assert_eq!(manifest.lines().count(), 2);
    for line in manifest.lines() {
        let v: serde_json::Value = serde_json::from_str(line).expect("json");
        let wav = out.join(v["audio_filepath"].as_str().expect("path"));
        let reader = hound::WavReader::open(&wav).expect("readable wav");
        assert_eq!(reader.spec().sample_rate, 16_000);
        assert_eq!(reader.spec().bits_per_sample, 16);
    }
    let readme = std::fs::read_to_string(out.join("README.md")).expect("readme");
    assert!(readme.contains("NOT encrypted"));
    assert!(store
        .export(
            &out,
            &ExportFilter {
                only_recognition: true,
                include_unreviewed: true,
                ..ExportFilter::default()
            }
        )
        .map(|s| s.dictations == 0)
        .expect("export"));
}
