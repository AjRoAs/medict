//! The options of the text format window, whole and streamed.

use medict_core::text::{process, StreamProcessor};
use medict_core::{Capitals, DigitKinds, NumberStyle, Profile, PunctuationMode};

fn check(p: &Profile, cases: &[(&str, &str)]) {
    for (from, to) in cases {
        assert_eq!(process(from, p), *to, "{from:?}");
        let mut stream = StreamProcessor::new(p.clone());
        let mut out: String = from.split_whitespace().map(|w| stream.push(w)).collect();
        out += &stream.finish();
        assert_eq!(out, *to, "word by word: {from:?}");
    }
}

#[test]
fn figures_the_model_wrote_get_their_units() {
    check(
        &Profile::general(),
        &[
            ("Toma 5 miligramos de apixabán", "Toma 5 mg de apixabán"),
            ("a 72 latidos por minuto", "A 72 lpm"),
            (
                "Tensión 120/80 milímetros de mercurio",
                "Tensión 120/80 mmHg",
            ),
            ("temperatura 37.2 grados.", "Temperatura 37,2 °C."),
            ("a 38 grados centígrados", "A 38 °C"),
            // As likely an angle.
            ("flexión de 90 grados", "Flexión de 90 grados"),
            ("saturación 98 por ciento", "Saturación 98%"),
            ("tensión 120 sobre 80, estable", "Tensión 120/80, estable"),
            ("120 sobre 80 milímetros de mercurio", "120/80 mmHg"),
            ("5 sobre el total", "5 sobre el total"),
            ("disco L5 milímetros", "Disco L5 milímetros"),
            ("medida 1.500 gramos", "Medida 1.500 g"),
        ],
    );
}

#[test]
fn each_kind_of_number_can_stay_in_words() {
    let with = |counts, decimals, ratios| Profile {
        digit_kinds: DigitKinds {
            counts,
            decimals,
            ratios,
        },
        ..Profile::general()
    };
    check(
        &with(false, true, true),
        &[
            ("cuarenta y cinco años", "Cuarenta y cinco años"),
            ("cuarenta y cinco miligramos", "45 mg"),
        ],
    );
    check(
        &with(true, false, true),
        &[("tres coma cinco miligramos", "Tres coma cinco miligramos")],
    );
    check(
        &with(true, true, false),
        &[("ciento veinte sobre ochenta", "Ciento veinte sobre ochenta")],
    );
    let no_units = Profile {
        units: false,
        decimal_separator: Some('.'),
        ..Profile::general()
    };
    check(
        &no_units,
        &[
            ("cinco miligramos", "Cinco miligramos"),
            ("treinta y siete coma dos grados", "37.2 grados"),
            ("5 miligramos", "5 miligramos"),
        ],
    );
}

#[test]
fn numbers_in_words() {
    let es = Profile {
        numbers: NumberStyle::Words,
        ..Profile::general()
    };
    check(
        &es,
        &[
            ("Tensión 120/80.", "Tensión ciento veinte sobre ochenta."),
            ("37,2 °C", "Treinta y siete coma dos grados"),
            ("3,05", "Tres coma cero cinco"),
            ("en 2025", "En dos mil veinticinco"),
            ("a 98%, estable", "A noventa y ocho por ciento, estable"),
            ("1 mg y 21 mg", "Un miligramo y veintiún miligramos"),
            ("200 UI", "Doscientas unidades internacionales"),
            ("5mg (100 ml)", "Cinco miligramos (cien mililitros)"),
            ("21000 g", "Veintiún mil gramos"),
            ("12.500", "Doce mil quinientos"),
            ("31", "Treinta y uno"),
            // Gender unknown, dates, hours, codes.
            ("21 semanas", "21 semanas"),
            ("el 12/05/2024 a las 10:30", "El 12/05/2024 a las 10:30"),
            ("el 10/05", "El 10/05"),
            ("L5 y 007", "L5 y 007"),
            ("45 años", "Cuarenta y cinco años"),
        ],
    );
    let dictated = Profile {
        punctuation: PunctuationMode::Dictated,
        ..es
    };
    check(
        &dictated,
        &[
            ("tres coma cinco coma estable", "Tres coma cinco, estable"),
            ("37,2 grados punto", "Treinta y siete coma dos grados."),
        ],
    );
    let en = Profile {
        language: "en".into(),
        numbers: NumberStyle::Words,
        ..Profile::general()
    };
    check(
        &en,
        &[
            ("120/80", "One hundred twenty over eighty"),
            (
                "1 mg and 21.5 kg",
                "One milligram and twenty-one point five kilograms",
            ),
            ("1,500 g", "One thousand five hundred grams"),
        ],
    );
}

/// A model punctuates around the commands it writes as words.
#[test]
fn hybrid_commands_with_the_signs_of_the_model() {
    let p = Profile {
        punctuation: PunctuationMode::Hybrid,
        ..Profile::general()
    };
    check(
        &p,
        &[
            (
                "Temperatura 37,2 grados punto y aparte. Toma 5 miligramos.",
                "Temperatura 37,2 °C.\nToma 5 mg.",
            ),
            ("Sin fiebre, punto y aparte. Plan.", "Sin fiebre.\nPlan."),
            ("Estable. Nueva línea. Plan.", "Estable.\nPlan."),
            (
                "Quiste, abrir paréntesis, simple, cerrar paréntesis.",
                "Quiste, (simple,).",
            ),
            ("Un punto de sutura. Bien.", "Un punto de sutura. Bien."),
        ],
    );
}

/// The vocabulary works word by word, but the dictated lines stay.
#[test]
fn vocabulary_keeps_the_dictated_lines() {
    let p = Profile {
        punctuation: PunctuationMode::Hybrid,
        vocabulary: vec!["Couinaud".into()],
        ..Profile::general()
    };
    check(
        &p,
        &[
            (
                "segmento couinaud nueva línea sin lesiones nuevo párrafo plan",
                "Segmento Couinaud\nSin lesiones\n\nPlan",
            ),
            ("sin lesiones punto y aparte plan", "Sin lesiones.\nPlan"),
        ],
    );
}

#[test]
fn capitals_and_cleanup() {
    let model = Profile {
        capitals: Capitals::Model,
        ..Profile::general()
    };
    check(&model, &[("hola. qué tal", "hola. qué tal")]);
    let upper = Profile {
        capitals: Capitals::Upper,
        ..Profile::general()
    };
    check(
        &upper,
        &[("toma cinco miligramos. Mide 12 mm", "TOMA 5 mg. MIDE 12 mm")],
    );
    let literal = Profile {
        remove_fillers: false,
        collapse_repeats: false,
        fillers: vec!["digamos".into()],
        ..Profile::general()
    };
    check(
        &literal,
        &[("ehh el el el digamos hígado", "Ehh el el el digamos hígado")],
    );
    let own = Profile {
        fillers: vec!["digamos".into(), "o sea".into(), " ".into(), "a+b".into()],
        ..Profile::general()
    };
    check(
        &own,
        &[(
            "O sea, el hígado digamos, o sea está normal, osea",
            "El hígado está normal, osea",
        )],
    );
}

/// Whatever the options, text given out while dictating is never taken back.
#[test]
fn streamed_text_matches_whole_text() {
    let texts = [
        "toma 5 miligramos y 1 mg luego 21 semanas con 37.2 grados centígrados punto",
        "a 72 latidos por minuto y 120/80 milímetros de mercurio o sea el o sea el digamos el hígado",
        "tres coma cinco coma 38 grados hoy cuarenta y cinco años ciento veinte sobre ochenta punto y aparte",
        "ehh o uh sea el uh el el 1 paciente 200 UI 98 por ciento mayúscula hola",
        "tensión 120 sobre 80 milímetros de mercurio y 3 sobre 10 sobre todo 5 sobre",
        "Sin fiebre, punto y aparte. Plan: abrir paréntesis, leve. Nueva línea. Fin, punto y coma, hoy.",
        "mide 37.2 por 12.5 milímetros nueva línea 5 latidos por minuto 37.2",
    ];
    let mut count = 0;
    let mut combination = 0;
    for numbers in [NumberStyle::Digits, NumberStyle::Words, NumberStyle::Keep] {
        for punctuation in [
            PunctuationMode::Auto,
            PunctuationMode::Dictated,
            PunctuationMode::Hybrid,
        ] {
            for capitals in [Capitals::Sentence, Capitals::Model, Capitals::Upper] {
                // Each combination with one set of switches: all of them
                // together take minutes.
                let flags = [0, 31, 0b01010u8, 0b10101, 0b01111][combination % 5];
                combination += 1;
                {
                    let on = |bit: u8| flags & (1 << bit) != 0;
                    let p = Profile {
                        numbers,
                        punctuation,
                        capitals,
                        digit_kinds: DigitKinds {
                            counts: on(0),
                            decimals: on(1),
                            ratios: on(1),
                        },
                        units: on(2),
                        remove_fillers: on(3),
                        collapse_repeats: on(4),
                        fillers: vec!["o sea".into(), "digamos".into()],
                        ..Profile::general()
                    };
                    for text in texts {
                        let whole = process(text, &p);
                        let words: Vec<&str> = text.split(' ').collect();
                        for size in [1, 3] {
                            let mut s = StreamProcessor::new(p.clone());
                            let mut out: String =
                                words.chunks(size).map(|w| s.push(&w.join(" "))).collect();
                            out.push_str(&s.finish());
                            assert_eq!(out, whole, "by {size}: {text:?}\n{p:?}");
                            count += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(count, 3 * 3 * 3 * 7 * 2);
}
