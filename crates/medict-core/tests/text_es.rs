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
    );
    format!("{}{}", out.text, numbers::flush(&out.carry, r))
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
    );
    let b = numbers::apply(
        &TextChunk {
            text: "cinco miligramos hoy".into(),
            carry: a.carry,
        },
        r,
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
    assert_eq!(r.commands.len(), 17);
    let c = r
        .commands
        .iter()
        .find(|c| c.phrase == "punto y aparte")
        .unwrap();
    assert_eq!(c.output, ".\n");
    assert!(c.hybrid && c.capitalize_next);
    assert!(LangRules::builtin("xx").is_none());
}
