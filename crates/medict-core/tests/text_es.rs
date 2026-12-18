use medict_core::text::{numbers, LangRules, TextChunk};

fn rules() -> &'static LangRules {
    LangRules::builtin("es").expect("es rules")
}

/// Whole-utterance normalization: one chunk, then flush the carry.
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
        ("cinco miligramos", "5 mg"),
        ("tres coma cinco", "3,5"),
        ("tres coma cinco miligramos", "3,5 mg"),
        ("ciento veinte sobre ochenta", "120/80"),
        ("treinta y siete coma dos grados", "37,2 °C"),
        ("treinta y siete grados centígrados", "37 °C"),
        ("dos mil veinticinco", "2025"),
        ("noventa y ocho por ciento", "98%"),
        (
            "un paciente de cuarenta años",
            "un paciente de cuarenta años",
        ),
        ("una vez al día", "una vez al día"),
        ("cuarenta y cinco años", "45 años"),
        ("setenta y dos latidos por minuto", "72 lpm"),
        ("veintiún miligramos", "21 mg"),
        ("treinta y un miligramos", "31 mg"),
        ("doscientos cincuenta miligramos", "250 mg"),
        (
            "quinientos miligramos cada ocho horas",
            "500 mg cada ocho horas",
        ),
        ("novecientos noventa y nueve", "999"),
        ("cero coma cinco miligramos", "0,5 mg"),
        ("tres coma cero cinco", "3,05"),
        (
            "ciento veinte sobre ochenta milímetros de mercurio",
            "120/80 mmHg",
        ),
        ("Cinco Miligramos", "5 mg"),
        ("dos puntos", "dos puntos"),
        ("coma y punto", "coma y punto"),
        (
            "el paciente tiene tres, coma",
            "el paciente tiene tres, coma",
        ),
        (
            "dosis de diez mililitros, luego cinco",
            "dosis de 10 ml, luego cinco",
        ),
        ("mil miligramos", "1000 mg"),
        ("un miligramo", "un miligramo"),
    ];
    for (input, expected) in cases {
        assert_eq!(norm(input), expected, "input: {input:?}");
    }
}

#[test]
fn carry_incomplete_decimal() {
    let out = numbers::apply(
        &TextChunk {
            text: "dosis de tres coma".into(),
            carry: String::new(),
        },
        rules(),
        &Default::default(),
    );
    assert_eq!(out.text, "dosis de ");
    assert_eq!(out.carry, "tres coma");
}

#[test]
fn carry_completes_in_next_chunk() {
    let r = rules();
    let a = numbers::apply(
        &TextChunk {
            text: "dosis de tres coma".into(),
            carry: String::new(),
        },
        r,
        &Default::default(),
    );
    let b = numbers::apply(
        &TextChunk {
            text: "cinco miligramos hoy".into(),
            carry: a.carry,
        },
        r,
        &Default::default(),
    );
    assert_eq!(format!("{}{}", a.text, b.text), "dosis de 3,5 mg hoy");
    assert_eq!(b.carry, "");
}

#[test]
fn carry_bare_number_and_ratio_and_conjunction() {
    let r = rules();
    let c = |t: &str| {
        numbers::apply(
            &TextChunk {
                text: t.into(),
                carry: String::new(),
            },
            r,
            &Default::default(),
        )
    };
    let o = c("presion ciento veinte sobre");
    assert_eq!(
        (o.text.as_str(), o.carry.as_str()),
        ("presion ", "ciento veinte sobre")
    );
    let o = c("tiene treinta y");
    assert_eq!((o.text.as_str(), o.carry.as_str()), ("tiene ", "treinta y"));
    let o = c("tiene cuarenta");
    assert_eq!((o.text.as_str(), o.carry.as_str()), ("tiene ", "cuarenta"));
    let o = c("dos mil");
    assert_eq!(o.carry, "dos mil");
    // a finished number followed by text is not carried
    let o = c("tiene cuarenta años");
    assert_eq!(
        (o.text.as_str(), o.carry.as_str()),
        ("tiene cuarenta años", "")
    );
    // number + partial multiword unit waits for the rest
    let o = c("setenta latidos por");
    assert_eq!(o.carry, "setenta latidos por");
    // sentence-final punctuation closes a number
    let o = c("son cinco.");
    assert_eq!((o.text.as_str(), o.carry.as_str()), ("son cinco.", ""));
}

#[test]
fn loads_commands_for_task_4() {
    let r = rules();
    assert_eq!(r.decimal_separator, ',');
    assert_eq!(r.commands.len(), 62);
    let c = r
        .commands
        .iter()
        .find(|c| c.phrase == "punto y aparte")
        .unwrap();
    assert_eq!(c.output, ".\n");
    assert!(c.hybrid && c.capitalize_next);
    assert!(LangRules::builtin("xx").is_none());
}

// ---- puntuación, vocabulario y limpieza (Task 4) ----

use medict_core::text::process;
use medict_core::{NumberStyle, Profile, PunctuationMode, Replacement};

fn profile(lang: &str, mode: PunctuationMode) -> Profile {
    Profile {
        id: "t".into(),
        name: "t".into(),
        language: lang.into(),
        punctuation: mode,
        numbers: NumberStyle::Digits,
        vocabulary: vec![],
        replacements: vec![],
        ..Profile::general()
    }
}

#[test]
fn dictated_punctuation() {
    let p = profile("es", PunctuationMode::Dictated);
    assert_eq!(
        process("paciente estable coma sin fiebre punto", &p),
        "Paciente estable, sin fiebre."
    );
    assert_eq!(
        process(
            "motivo de consulta dos puntos dolor torácico punto y aparte exploración",
            &p
        ),
        "Motivo de consulta: dolor torácico.\nExploración"
    );
    assert_eq!(
        process("dosis de tres coma cinco miligramos punto", &p),
        "Dosis de 3,5 mg."
    );
    // The model's commas and periods may be dictated ones; `?!` never are.
    assert_eq!(
        process("¡Hola, mundo! Bien. tres coma cinco", &p),
        "Hola, mundo Bien. 3,5"
    );
}

#[test]
fn hybrid_punctuation() {
    let p = profile("es", PunctuationMode::Hybrid);
    assert_eq!(
        process(
            "Desde el punto de vista clínico, estable nueva línea plan",
            &p
        ),
        "Desde el punto de vista clínico, estable\nPlan"
    );
    // "dos puntos" is ordinary speech here: it must stay words, never ":".
    for phrase in [
        "se colocan dos puntos de sutura",
        "la hemoglobina bajó dos puntos",
    ] {
        let out = process(phrase, &p);
        assert!(!out.contains(':'), "{phrase:?} -> {out:?}");
        assert!(out.contains("puntos"), "{phrase:?} -> {out:?}");
    }
}

#[test]
fn auto_applies_no_commands() {
    let p = profile("es", PunctuationMode::Auto);
    assert_eq!(
        process("tiene buena evolución punto", &p),
        "Tiene buena evolución punto"
    );
}

#[test]
fn replacements_whole_word() {
    let mut p = profile("es", PunctuationMode::Auto);
    p.replacements.push(Replacement {
        from: "fa".into(),
        to: "FA".into(),
        case_sensitive: false,
    });
    assert_eq!(
        process("paciente con fa crónica", &p),
        "Paciente con FA crónica"
    );
    assert_eq!(process("paciente con fármaco", &p), "Paciente con fármaco");
    p.replacements[0].case_sensitive = true;
    assert_eq!(process("Fa y fa", &p), "Fa y FA");
}

#[test]
fn capitalization_and_cleanup() {
    let p = profile("es", PunctuationMode::Auto);
    assert_eq!(
        process("¿cómo está? bien. ¡excelente!  ok", &p),
        "¿Cómo está? bien. ¡Excelente! ok"
    );
    assert_eq!(process("hola ehh  mundo", &p), "Hola mundo");
}

#[test]
fn unknown_language_only_vocab_and_cleanup() {
    let p = profile("fr", PunctuationMode::Dictated);
    assert_eq!(process("bonjour coma cinq", &p), "Bonjour coma cinq");
}

#[test]
fn accentless_units() {
    let p = profile("es", PunctuationMode::Auto);
    assert_eq!(process("cinco centimetros", &p), "5 cm");
    assert_eq!(process("diez milimetros", &p), "10 mm");
}

#[test]
fn trace_maps_numbers_and_replacements_back_to_raw() {
    let mut p = profile("es", PunctuationMode::Auto);
    p.replacements.push(Replacement {
        from: "fa".into(),
        to: "fibrilación auricular".into(),
        case_sensitive: false,
    });
    let raw = "paciente con fa tome cinco miligramos";
    let (out, spans) = medict_core::text::process_traced(raw, &p);
    assert_eq!(out, process(raw, &p), "the trace must not change the text");
    assert_eq!(out, "Paciente con fibrilación auricular tome 5 mg");
    let pairs: Vec<(&str, &str)> = spans
        .iter()
        .map(|s| (&raw[s.raw.clone()], &out[s.inserted.clone()]))
        .collect();
    assert_eq!(
        pairs,
        [
            ("paciente", "Paciente"),
            ("con", "con"),
            ("fa", "fibrilación auricular"),
            ("tome", "tome"),
            ("cinco miligramos", "5 mg"),
        ]
    );
}

#[test]
fn dictated_symbols_capitals_and_roman_numerals() {
    let p = profile("es", PunctuationMode::Hybrid);
    assert_eq!(
        process("fractura de Lisfranc tipo romano dos.", &p),
        "Fractura de Lisfranc tipo II."
    );
    assert_eq!(process("par craneal número romano 6", &p), "Par craneal VI");
    // Not a number: the words stay as said.
    assert_eq!(
        process("derecho romano clásico", &p),
        "Derecho romano clásico"
    );
    assert_eq!(
        process(
            "control con doctor mayúscula pérez y todo mayúsculas tac",
            &p
        ),
        "Control con doctor Pérez y TAC"
    );
    assert_eq!(
        process("correo juan arroba medict punto cl", &p),
        "Correo juan@medict punto cl"
    );
    assert_eq!(
        process(
            "valor de 5 más menos 2 abrir corchete nota cerrar corchete",
            &p
        ),
        "Valor de 5 ± 2 [nota]"
    );
}
