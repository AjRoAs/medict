use medict_core::{
    ChunkingSettings, CoreEvent, Host, NoticeCode, Paths, Profile, ProfileStore, Settings,
    SettingsStore,
};

fn host() -> (
    tempfile::TempDir,
    Host,
    crossbeam_channel::Receiver<CoreEvent>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let (host, rx) = Host::new(Paths::in_dir(tmp.path()));
    (tmp, host, rx)
}

fn invalid_config_details(rx: &crossbeam_channel::Receiver<CoreEvent>) -> Vec<Option<String>> {
    rx.try_iter()
        .filter_map(|e| match e {
            CoreEvent::Notice(n) if n.code == NoticeCode::InvalidConfig => Some(n.detail),
            _ => None,
        })
        .collect()
}

#[test]
fn defaults_roundtrip() {
    let (_tmp, host, _rx) = host();
    let store = SettingsStore::load(&host);
    assert_eq!(store.get(), Settings::default());
    store.update(|_| {}).unwrap();
    let reloaded = SettingsStore::load(&host);
    assert_eq!(reloaded.get(), Settings::default());
}

#[test]
fn update_persists_and_emits() {
    let (_tmp, host, rx) = host();
    let store = SettingsStore::load(&host);
    store.update(|s| s.language = "en".into()).unwrap();
    assert!(rx.try_iter().any(|e| e == CoreEvent::SettingsChanged));
    assert_eq!(SettingsStore::load(&host).get().language, "en");
}

#[test]
fn corrupt_settings_falls_back() {
    let (_tmp, host, rx) = host();
    let path = host.paths().data_dir.join("settings.json");
    std::fs::write(&path, "{not json").unwrap();
    let store = SettingsStore::load(&host);
    assert_eq!(store.get(), Settings::default());
    assert!(host.paths().data_dir.join("settings.json.bad").exists());
    assert_eq!(
        invalid_config_details(&rx),
        vec![Some(path.display().to_string())]
    );
}

#[test]
fn chunking_is_clamped() {
    let (_tmp, host, _rx) = host();
    let store = SettingsStore::load(&host);
    let s = store
        .update(|s| {
            s.chunking = ChunkingSettings {
                target_secs: 1.0,
                min_secs: 50.0,
                max_secs: 500.0,
                min_pause_ms: 5,
            }
        })
        .unwrap();
    assert_eq!(
        s.chunking,
        ChunkingSettings {
            target_secs: 5.0,
            min_secs: 5.0,
            max_secs: 60.0,
            min_pause_ms: 50
        }
    );
    assert_eq!(store.get().chunking, s.chunking);
}

#[test]
fn unknown_fields_ignored() {
    let (_tmp, host, rx) = host();
    std::fs::write(
        host.paths().data_dir.join("settings.json"),
        r#"{"language":"en","future_field":42}"#,
    )
    .unwrap();
    let store = SettingsStore::load(&host);
    assert_eq!(store.get().language, "en");
    assert!(invalid_config_details(&rx).is_empty());
}

#[test]
fn first_run_creates_general_profile() {
    let (_tmp, host, _rx) = host();
    let store = ProfileStore::load(&host);
    let list = store.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "general");
    assert_eq!(list[0].name, "General");
    assert_eq!(list[0].language, "es");
    assert!(list[0].numbers);
    assert!(host.paths().profiles_dir.join("general.toml").exists());
}

#[test]
fn invalid_profile_skipped() {
    let (_tmp, host, rx) = host();
    ProfileStore::load(&host);
    let bad = host.paths().profiles_dir.join("bad.toml");
    std::fs::write(&bad, "name = [").unwrap();
    let store = ProfileStore::load(&host);
    assert_eq!(store.list().len(), 1);
    assert_eq!(
        invalid_config_details(&rx),
        vec![Some(bad.display().to_string())]
    );
}

#[test]
fn profile_save_get_and_toml_shape() {
    let (_tmp, host, rx) = host();
    let store = ProfileStore::load(&host);
    let p: Profile = toml::from_str(
        r#"
name = "Cardiología"
language = "es"
punctuation = "hybrid"
numbers = true
vocabulary = ["bisoprolol"]

[[replacements]]
from = "fa"
to = "FA"
"#,
    )
    .map(|mut p: Profile| {
        p.id = "cardiologia".into();
        p
    })
    .unwrap();
    store.save(p.clone()).unwrap();
    assert!(rx.try_iter().any(|e| e == CoreEvent::ProfilesChanged));
    assert_eq!(store.get("cardiologia"), Some(p.clone()));
    assert_eq!(ProfileStore::load(&host).get("cardiologia"), Some(p));
    store.delete("cardiologia").unwrap();
    assert!(store.get("cardiologia").is_none());
}

#[test]
fn cannot_delete_last_profile() {
    let (_tmp, host, _rx) = host();
    let store = ProfileStore::load(&host);
    assert!(store.delete("general").is_err());
    assert_eq!(store.list().len(), 1);
}
