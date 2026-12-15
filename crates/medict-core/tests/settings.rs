use medict_core::{
    ChunkingSettings, CoreEvent, Host, NoticeCode, NumberStyle, Paths, Profile, ProfileStore,
    Settings, SettingsStore,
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
    assert_eq!(list[0].numbers, NumberStyle::Digits);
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

/// A profile saved before the text format options reads as it behaved.
#[test]
fn older_profiles_keep_their_numbers_setting() {
    let read = |numbers: &str| {
        toml::from_str::<Profile>(&format!("name = \"a\"\nlanguage = \"es\"\n{numbers}"))
    };
    assert_eq!(read("numbers = true").unwrap().numbers, NumberStyle::Digits);
    assert_eq!(read("numbers = false").unwrap().numbers, NumberStyle::Keep);
    assert_eq!(read("").unwrap().numbers, NumberStyle::Keep);
    let p = read("numbers = \"words\"").unwrap();
    assert_eq!(p.numbers, NumberStyle::Words);
    assert!(p.units && p.remove_fillers && p.collapse_repeats);
    assert_eq!(p.digit_kinds, Profile::general().digit_kinds);
    assert!(read("numbers = \"x\"").is_err());
}

#[test]
fn cannot_delete_last_profile() {
    let (_tmp, host, _rx) = host();
    let store = ProfileStore::load(&host);
    assert!(store.delete("general").is_err());
    assert_eq!(store.list().len(), 1);
}

/// A settings file that exists but can't be read as text (here: invalid
/// UTF-8) is never replaced by defaults: a `.bad` copy, a notice, and the
/// store refuses to save until the file reads again.
#[test]
fn unreadable_settings_are_never_overwritten() {
    let (_tmp, host, rx) = host();
    let path = host.paths().data_dir.join("settings.json");
    let bytes: &[u8] = b"{\"language\": \"en\", \"x\": \"\xff\xfe\"}";
    std::fs::write(&path, bytes).unwrap();

    let store = SettingsStore::load(&host);
    let bad = host.paths().data_dir.join("settings.json.bad");
    assert_eq!(std::fs::read(&bad).unwrap(), bytes, "the .bad copy");
    let details = invalid_config_details(&rx);
    assert_eq!(details.len(), 1, "{details:?}");
    let detail = details[0].clone().unwrap_or_default();
    assert!(detail.contains(&path.display().to_string()), "{detail}");

    // Saving is refused (with a notice) and the file is untouched.
    assert!(store.update(|s| s.language = "es".into()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes, "original unchanged");
    assert_eq!(invalid_config_details(&rx).len(), 1, "a notice per refusal");

    // Once the file reads again, saving works on top of what it holds.
    std::fs::write(&path, r#"{"language":"en","autostart":true}"#).unwrap();
    let saved = store.update(|s| s.start_hidden = true).unwrap();
    assert_eq!(saved.language, "en");
    assert!(saved.autostart && saved.start_hidden);
    assert_eq!(SettingsStore::load(&host).get(), saved);
}

/// Only a missing file means "first run, use the defaults".
#[test]
fn missing_settings_use_defaults_and_save() {
    let (_tmp, host, rx) = host();
    let store = SettingsStore::load(&host);
    assert_eq!(store.get(), Settings::default());
    assert!(invalid_config_details(&rx).is_empty());
    store.update(|s| s.language = "en".into()).unwrap();
    assert_eq!(SettingsStore::load(&host).get().language, "en");
}
