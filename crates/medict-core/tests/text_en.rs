use medict_core::text::{numbers, LangRules, TextChunk};

fn rules() -> &'static LangRules {
    LangRules::builtin("en").expect("en rules")
}

fn norm(s: &str) -> String {
    let r = rules();
    let out = numbers::apply(
        &TextChunk {
            text: s.to_string(),
            carry: String::new(),
        },
        r,
        &Default::default(),
    );
    format!(
        "{}{}",
        out.text,
        numbers::flush(&out.carry, r, &Default::default())
    )
}

#[test]
fn numbers_table() {
    let cases = [
        ("five milligrams", "5 mg"),
        ("three point five", "3.5"),
        ("three point five milligrams", "3.5 mg"),
        ("one hundred twenty over eighty", "120/80"),
        ("ninety eight percent", "98%"),
        ("one of them", "one of them"),
        ("a point of care test", "a point of care test"),
        ("twenty-one", "21"),
        ("twenty one milligrams", "21 mg"),
        ("two thousand twenty five", "2025"),
        ("thirty seven point two degrees celsius", "37.2 °C"),
        ("seventy two beats per minute", "72 bpm"),
        (
            "one hundred twenty over eighty millimeters of mercury",
            "120/80 mmHg",
        ),
        ("he is forty years old", "he is forty years old"),
        ("forty five years", "45 years"),
        ("point to the left", "point to the left"),
        ("one point five", "1.5"),
        ("one milligram", "one milligram"),
    ];
    for (input, expected) in cases {
        assert_eq!(norm(input), expected, "input: {input:?}");
    }
}

#[test]
fn carry_incomplete_decimal() {
    let out = numbers::apply(
        &TextChunk {
            text: "dose of three point".into(),
            carry: String::new(),
        },
        rules(),
        &Default::default(),
    );
    assert_eq!(out.text, "dose of ");
    assert_eq!(out.carry, "three point");
}

#[test]
fn carry_completes_in_next_chunk() {
    let r = rules();
    let a = numbers::apply(
        &TextChunk {
            text: "pressure one hundred twenty over".into(),
            carry: String::new(),
        },
        r,
        &Default::default(),
    );
    assert_eq!(a.carry, "one hundred twenty over");
    let b = numbers::apply(
        &TextChunk {
            text: "eighty today".into(),
            carry: a.carry,
        },
        r,
        &Default::default(),
    );
    assert_eq!(format!("{}{}", a.text, b.text), "pressure 120/80 today");
}

#[test]
fn loads_commands_for_task_4() {
    let r = rules();
    assert_eq!(r.decimal_separator, '.');
    assert!(r
        .commands
        .iter()
        .any(|c| c.phrase == "full stop" && c.output == "."));
    assert!(r.commands.iter().any(|c| c.phrase == "exclamation point"));
    assert_eq!(r.commands.len(), 48);
}

use medict_core::text::process;
use medict_core::{NumberStyle, Profile, PunctuationMode};

#[test]
fn dictated_punctuation_en() {
    let p = Profile {
        id: "t".into(),
        name: "t".into(),
        language: "en".into(),
        punctuation: PunctuationMode::Dictated,
        numbers: NumberStyle::Digits,
        vocabulary: vec![],
        replacements: vec![],
        ..Profile::general()
    };
    assert_eq!(
        process("patient is stable comma afebrile period", &p),
        "Patient is stable, afebrile."
    );
    assert_eq!(
        process("take five milligrams new line next", &p),
        "Take 5 mg\nNext"
    );
}

#[test]
fn dictated_symbols_capitals_and_roman_numerals() {
    let p = Profile {
        id: "t".into(),
        name: "t".into(),
        language: "en".into(),
        punctuation: PunctuationMode::Hybrid,
        numbers: NumberStyle::Digits,
        vocabulary: vec![],
        replacements: vec![],
        ..Profile::general()
    };
    assert_eq!(
        process("cranial nerve roman numeral seven palsy", &p),
        "Cranial nerve VII palsy"
    );
    assert_eq!(
        process("seen by doctor cap smith", &p),
        "Seen by doctor Smith"
    );
    assert_eq!(process("left slash right ratio", &p), "Left/right ratio");
}
