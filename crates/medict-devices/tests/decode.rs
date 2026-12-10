use medict_devices::{
    builtin_profiles, load_profiles, ButtonSpec, Decoder, DeviceProfile, DictationButton as B,
};
use std::collections::HashSet;

fn synthetic(buttons: Vec<ButtonSpec>) -> DeviceProfile {
    DeviceProfile {
        name: "synthetic".into(),
        vendor_id: 0xffff,
        product_ids: vec![1],
        usage_page: None,
        buttons,
        leds: vec![],
        verified: false,
    }
}

fn spec(button: B, byte: usize, mask: u8) -> ButtonSpec {
    ButtonSpec { button, byte, mask }
}

#[test]
fn decoder_emits_transitions() {
    let mut d = Decoder::new(&synthetic(vec![spec(B::Record, 1, 0x01)]));
    assert_eq!(d.feed(&[0, 0]), vec![]);
    assert_eq!(d.feed(&[0, 1]), vec![(B::Record, true)]);
    assert_eq!(d.feed(&[0, 1]), vec![]);
    assert_eq!(d.feed(&[0, 0]), vec![(B::Record, false)]);
}

#[test]
fn first_report_compares_against_all_released() {
    let mut d = Decoder::new(&synthetic(vec![spec(B::Record, 1, 0x01)]));
    assert_eq!(d.feed(&[0, 1]), vec![(B::Record, true)]);
}

#[test]
fn two_buttons_same_report() {
    let mut d = Decoder::new(&synthetic(vec![
        spec(B::Play, 1, 0x04),
        spec(B::Rewind, 1, 0x10),
        spec(B::F1, 2, 0x02),
    ]));
    assert_eq!(
        d.feed(&[0, 0x14, 0x02]),
        vec![(B::Play, true), (B::Rewind, true), (B::F1, true)]
    );
    assert_eq!(d.feed(&[0, 0x10, 0x02]), vec![(B::Play, false)]);
    assert_eq!(d.feed(&[0, 0, 0]), vec![(B::Rewind, false), (B::F1, false)]);
}

#[test]
fn short_report_is_ignored_without_panic() {
    let mut d = Decoder::new(&synthetic(vec![
        spec(B::Record, 1, 0x01),
        spec(B::Stop, 5, 0x01),
    ]));
    assert_eq!(d.feed(&[0, 1]), vec![(B::Record, true)]);
    assert_eq!(d.feed(&[]), vec![]);
    // State of the button whose byte is missing is kept; no spurious release.
    assert_eq!(d.feed(&[0, 1, 0, 0, 0, 1]), vec![(B::Stop, true)]);
}

#[test]
fn button_names_roundtrip() {
    for name in [
        "Record",
        "Stop",
        "Play",
        "Rewind",
        "FastForward",
        "EndOfLetter",
        "Insert",
        "F1",
        "F2",
        "F3",
        "F4",
        "Trigger",
        "Other(7)",
    ] {
        let b: B = name.parse().unwrap();
        assert_eq!(b.to_string(), name);
    }
    assert!("Bogus".parse::<B>().is_err());
    assert!("Other(300)".parse::<B>().is_err());
}

#[test]
fn builtin_profiles_parse() {
    let profiles = builtin_profiles();
    assert!(profiles.len() >= 5);
    let mut seen = HashSet::new();
    for p in &profiles {
        assert!(!p.verified, "{} must stay unverified", p.name);
        for pid in &p.product_ids {
            assert!(
                seen.insert((p.vendor_id, *pid)),
                "duplicate VID/PID {:04x}:{:04x}",
                p.vendor_id,
                pid
            );
        }
    }
}

#[test]
fn builtin_speechmike_decodes_known_report() {
    // Report captured by speechmike-ptt tests: REC down on a SpeechMike III.
    let p = builtin_profiles()
        .into_iter()
        .find(|p| p.vendor_id == 0x0911 && p.product_ids.contains(&0x0c1c))
        .unwrap();
    let mut d = Decoder::new(&p);
    let rec_down = [0x80, 0, 0, 0, 0, 0x35, 0, 0, 0x01];
    assert_eq!(d.feed(&rec_down), vec![(B::Record, true)]);
    let play_rec = [0x80, 0, 0, 0, 0, 0, 0, 0, 0x05];
    assert_eq!(d.feed(&play_rec), vec![(B::Play, true)]);
}

#[test]
fn builtin_powermic_decodes_dictate() {
    let p = builtin_profiles()
        .into_iter()
        .find(|p| p.vendor_id == 0x0554 && p.product_ids.contains(&0x1001))
        .unwrap();
    let mut d = Decoder::new(&p);
    assert_eq!(d.feed(&[0x00, 0x04, 0x00]), vec![(B::Record, true)]);
    assert_eq!(d.feed(&[0x00, 0x00, 0x00]), vec![(B::Record, false)]);
}

#[test]
fn user_profile_overrides_builtin() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("mine.toml"),
        r#"
name = "My SpeechMike"
vendor_id = 0x0911
product_ids = [0x0c1c]
verified = true

[[buttons]]
button = "Trigger"
byte = 3
mask = 0x80
"#,
    )
    .unwrap();
    let (profiles, errors) = load_profiles(dir.path());
    assert!(errors.is_empty());
    let hits: Vec<_> = profiles
        .iter()
        .filter(|p| p.vendor_id == 0x0911 && p.product_ids.contains(&0x0c1c))
        .collect();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "My SpeechMike");
    // Other builtins survive.
    assert!(profiles.iter().any(|p| p.vendor_id == 0x0554));
}

#[test]
fn invalid_user_profile_is_reported_and_skipped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("bad.toml"), "name = [").unwrap();
    std::fs::write(dir.path().join("notes.txt"), "ignored").unwrap();
    let (profiles, errors) = load_profiles(dir.path());
    assert_eq!(profiles.len(), builtin_profiles().len());
    assert_eq!(errors.len(), 1);
    assert!(errors[0].0.ends_with("bad.toml"));
}

#[test]
fn missing_dir_yields_builtins() {
    let dir = tempfile::tempdir().unwrap();
    let (profiles, errors) = load_profiles(&dir.path().join("nope"));
    assert_eq!(profiles.len(), builtin_profiles().len());
    assert!(errors.is_empty());
}
