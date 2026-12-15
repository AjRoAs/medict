use medict_core::text::{process, StreamProcessor};
use medict_core::{NumberStyle, Profile, PunctuationMode, Replacement};

fn profile(lang: &str, mode: PunctuationMode) -> Profile {
    Profile {
        id: "t".into(),
        name: "t".into(),
        language: lang.into(),
        punctuation: mode,
        numbers: NumberStyle::Digits,
        vocabulary: vec![],
        replacements: vec![Replacement {
            from: "fa".into(),
            to: "FA".into(),
            case_sensitive: false,
        }],
        ..Profile::general()
    }
}

fn stream(parts: &[&str], p: &Profile) -> String {
    let mut sp = StreamProcessor::new(p.clone());
    let mut out = String::new();
    for part in parts {
        out.push_str(&sp.push(part));
    }
    out.push_str(&sp.finish());
    out
}

#[test]
fn key_case() {
    let p = profile("es", PunctuationMode::Dictated);
    assert_eq!(
        stream(&["dosis de tres coma", "cinco miligramos punto"], &p),
        "Dosis de 3,5 mg."
    );
}

#[test]
fn every_split_matches_whole() {
    let es = [
        "paciente estable coma sin fiebre punto",
        "motivo de consulta dos puntos dolor torácico punto y aparte exploración",
        "dosis de tres coma cinco miligramos punto",
        "presión arterial ciento veinte sobre ochenta milímetros de mercurio punto",
        "paciente con fa crónica nueva línea plan dos puntos revisar punto y seguido alta",
        "tomar doscientos cincuenta miligramos cada ocho horas punto",
        "temperatura treinta y siete coma dos grados punto y coma sin tos",
        "um bien bien bien abrir paréntesis ayer cerrar paréntesis nuevo párrafo fin",
        "tiene un paciente de cuarenta años punto y",
        "abrir interrogación cómo está cerrar interrogación bien",
    ];
    let en = [
        "patient is stable comma afebrile period",
        "give five milligrams new line then one hundred twenty over eighty",
        "temperature thirty seven point two degrees period new paragraph next",
    ];
    for (lang, set) in [("es", &es[..]), ("en", &en[..])] {
        for mode in [
            PunctuationMode::Dictated,
            PunctuationMode::Hybrid,
            PunctuationMode::Auto,
        ] {
            let p = profile(lang, mode);
            for s in set {
                let whole = process(s, &p);
                let words: Vec<&str> = s.split(' ').collect();
                assert_eq!(stream(&[s], &p), whole, "single {s:?}");
                for cut in 1..words.len() {
                    let a = words[..cut].join(" ");
                    let b = words[cut..].join(" ");
                    assert_eq!(
                        stream(&[&a, &b], &p),
                        whole,
                        "{lang} {mode:?} split {a:?} | {b:?}"
                    );
                }
                // word by word
                assert_eq!(stream(&words, &p), whole, "words {s:?}");
            }
        }
    }
}

#[test]
fn push_emits_stable_text_early() {
    let p = profile("es", PunctuationMode::Dictated);
    let mut sp = StreamProcessor::new(p);
    let first = sp.push("paciente estable coma sin");
    assert!(first.starts_with("Paciente estable,"), "{first:?}");
    let rest = format!("{first}{}{}", sp.push("fiebre"), sp.finish());
    assert_eq!(rest, "Paciente estable, sin fiebre");
}

fn assert_all_splits(p: &Profile, sentences: &[&str]) {
    for s in sentences {
        let whole = process(s, p);
        let words: Vec<&str> = s.split(' ').collect();
        for cut in 1..words.len() {
            let a = words[..cut].join(" ");
            let b = words[cut..].join(" ");
            assert_eq!(stream(&[&a, &b], p), whole, "split {a:?} | {b:?}");
        }
        assert_eq!(stream(&words, p), whole, "words {s:?}");
    }
}

#[test]
fn multiword_replacement_splits() {
    let mut p = profile("es", PunctuationMode::Auto);
    p.replacements = vec![Replacement {
        from: "dolor torácico".into(),
        to: "DT".into(),
        case_sensitive: false,
    }];
    assert_all_splits(
        &p,
        &[
            "paciente con dolor torácico agudo",
            "dolor dolor torácico fin",
        ],
    );
    assert_eq!(
        process("paciente con dolor torácico", &p),
        "Paciente con DT"
    );
}

#[test]
fn custom_vocabulary_splits() {
    let mut p = profile("en", PunctuationMode::Auto);
    p.replacements.clear();
    p.vocabulary = vec!["R&D".into(), "MacBook Pro".into(), "ChargeBee".into()];
    assert_all_splits(
        &p,
        &[
            "send it to R and D for review",
            "buy a Mac Book Pro today",
            "use Charge B for billing",
        ],
    );
}

#[test]
fn stutter_with_filler_splits() {
    let mut p = profile("es", PunctuationMode::Auto);
    p.replacements.clear();
    assert_all_splits(&p, &["bien bien um bien", "bien bien ehh bien bien ya"]);
    assert_eq!(process("bien bien ehh bien", &p), "Bien");
}

#[test]
fn word_action_waits_for_the_next_fragment() {
    let p = profile("es", PunctuationMode::Hybrid);
    let whole = "fractura tipo romano dos y doctor mayúscula soto";
    let parts = ["fractura tipo romano", "dos y doctor mayúscula", "soto"];
    assert_eq!(stream(&parts, &p), process(whole, &p));
    assert_eq!(stream(&parts, &p), "Fractura tipo II y doctor Soto");
}
