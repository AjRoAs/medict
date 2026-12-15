//! What a profile sends to the speech model besides the audio: vocabulary, a
//! context text, or an instruction, each only to the models that use it.

use crate::models::model_capabilities as caps;
use crate::profiles::Profile;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use transcribe_core::gguf::GgufFile;
use transcribe_core::prompting::{fit_terms_and_context, TermsFormat};
use transcribe_core::tokenizer::Tokenizer;

/// Tokens whisper keeps for vocabulary and context together
/// (`K_DEFAULT_MAX_PREV_CONTEXT` in transcribe-models' `whisper.rs`).
pub const WHISPER_PROMPT_TOKENS: usize = 223;

/// A saved context or instruction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptText {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub text: String,
}

/// The saved texts every profile can choose from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PromptLibrary {
    pub contexts: Vec<PromptText>,
    pub instructions: Vec<PromptText>,
}

/// What a model uses besides the audio.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Accepts {
    pub vocabulary: bool,
    /// Free text the model reads as what came before the audio.
    pub context: bool,
    /// An instruction that replaces the transcription request.
    pub instruction: bool,
}

impl Accepts {
    /// For a model of `architecture` whose vocabulary support is known.
    pub fn new(architecture: &str, vocabulary: bool) -> Accepts {
        Accepts {
            vocabulary,
            context: caps::supports_context(architecture),
            instruction: caps::supports_instruction(architecture),
        }
    }
}

/// What one run sends. An instruction excludes the other two.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnginePrompt {
    pub vocabulary: Vec<String>,
    pub context: Option<String>,
    pub instruction: Option<String>,
}

impl EnginePrompt {
    /// What `profile` sends to the model `model_id`.
    pub fn resolve(
        profile: &Profile,
        library: &PromptLibrary,
        model_id: &str,
        accepts: Accepts,
    ) -> EnginePrompt {
        let find = |texts: &[PromptText], id: Option<&String>| {
            let text = plain(&texts.iter().find(|t| Some(&t.id) == id)?.text);
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        };
        if accepts.instruction {
            let chosen = profile.instructions.get(model_id);
            if let Some(instruction) = find(&library.instructions, chosen) {
                return EnginePrompt {
                    instruction: Some(instruction),
                    ..EnginePrompt::default()
                };
            }
        }
        EnginePrompt {
            vocabulary: if accepts.vocabulary {
                profile
                    .engine_vocabulary()
                    .iter()
                    .map(|t| plain(t).trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect()
            } else {
                Vec::new()
            },
            context: accepts
                .context
                .then(|| find(&library.contexts, profile.context.as_ref()))
                .flatten(),
            instruction: None,
        }
    }
}

/// `text` with any control token (`<|endoftext|>`) broken up. Whisper and
/// granite refuse the whole run over one, which would lose the dictation.
fn plain(text: &str) -> String {
    text.replace("<|", "< |")
}

/// How much of a prompt whisper keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptFit {
    /// Vocabulary terms that fit, from the start of the list.
    pub terms: usize,
    /// Tokens of the first `own` terms, and of the rest.
    pub own_tokens: usize,
    pub pack_tokens: usize,
    pub context_tokens: usize,
    /// The part of the context that fits (its end).
    pub context: String,
    /// The context did not fit whole.
    pub context_cut: bool,
}

/// Counts prompts with a whisper model's own tokenizer.
pub struct PromptCounter {
    tokenizer: Tokenizer,
}

impl PromptCounter {
    /// Reads the tokenizer of the GGUF at `path` (no weights are loaded).
    pub fn open(path: &Path) -> Result<PromptCounter> {
        let gguf = GgufFile::open(path).with_context(|| format!("opening {}", path.display()))?;
        let tokenizer = Tokenizer::from_gguf(&gguf).context("reading the model's tokenizer")?;
        Ok(PromptCounter { tokenizer })
    }

    /// Fits `prompt` as whisper does: the context gives way first, then the
    /// terms at the end of the list. `own` is how many terms are the user's.
    pub fn fit(&self, prompt: &EnginePrompt, own: usize) -> Result<PromptFit> {
        let encode = |t: &str| Ok(self.tokenizer.encode(t)?);
        let format = TermsFormat {
            lead: " ",
            sep: ", ",
            trail: "",
        };
        let fit = |terms: &[String], context: &str| {
            fit_terms_and_context(
                &self.tokenizer,
                terms,
                &format,
                context,
                WHISPER_PROMPT_TOKENS,
                &encode,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))
        };
        let context = prompt
            .context
            .as_ref()
            .map(|c| format!(" {c}"))
            .unwrap_or_default();
        let all = fit(&prompt.vocabulary, &context)?;
        let own = own.min(all.n_terms);
        let own_tokens = fit(&prompt.vocabulary[..own], "")?.term_ids.len();
        let context_tokens = all.ctx_ids.len();
        let whole = encode(&context)
            .map_err(|e: transcribe_core::session::SessionError| anyhow::anyhow!("{e}"))?
            .len();
        Ok(PromptFit {
            terms: all.n_terms,
            own_tokens,
            pack_tokens: all.term_ids.len().saturating_sub(own_tokens),
            context_tokens,
            context: self.tokenizer.decode(&all.ctx_ids).trim().to_string(),
            context_cut: context_tokens < whole,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(id: &str, text: &str) -> PromptText {
        PromptText {
            id: id.into(),
            name: id.into(),
            text: text.into(),
        }
    }

    fn library() -> PromptLibrary {
        PromptLibrary {
            contexts: vec![text("c", "Hígado normal.")],
            instructions: vec![text("i", "Transcribe en español."), text("empty", " ")],
        }
    }

    fn profile() -> Profile {
        Profile {
            vocabulary: vec!["Couinaud".into(), " ".into()],
            context: Some("c".into()),
            instructions: [("granite".to_string(), "i".to_string())].into(),
            ..Profile::general()
        }
    }

    #[test]
    fn each_model_gets_only_what_it_uses() {
        let run = |arch: &str, id: &str, vocabulary| {
            EnginePrompt::resolve(&profile(), &library(), id, Accepts::new(arch, vocabulary))
        };
        let whisper = run("whisper", "w", true);
        assert_eq!(whisper.vocabulary, ["Couinaud"]);
        assert_eq!(whisper.context.as_deref(), Some("Hígado normal."));
        assert_eq!(whisper.instruction, None);

        let parakeet = run("parakeet", "p", true);
        assert_eq!(parakeet.vocabulary, ["Couinaud"]);
        assert_eq!(parakeet.context, None);

        assert_eq!(run("cohere_v2", "c", false), EnginePrompt::default());
    }

    #[test]
    fn an_instruction_is_per_model_and_replaces_the_vocabulary() {
        let accepts = Accepts::new("granite_speech", true);
        let run = |p: &Profile, id: &str| EnginePrompt::resolve(p, &library(), id, accepts);
        let granite = run(&profile(), "granite");
        assert_eq!(
            granite.instruction.as_deref(),
            Some("Transcribe en español.")
        );
        assert!(granite.vocabulary.is_empty());
        // Another model, a blank text or a deleted one: plain transcription.
        assert_eq!(run(&profile(), "granite-plus").vocabulary, ["Couinaud"]);
        for id in ["empty", "gone"] {
            let mut p = profile();
            p.instructions.insert("granite".into(), id.into());
            assert_eq!(run(&p, "granite").instruction, None);
            assert_eq!(run(&p, "granite").vocabulary, ["Couinaud"]);
        }
    }

    #[test]
    fn control_tokens_are_broken_up_and_the_rest_is_kept() {
        assert_eq!(plain("a <|endoftext|> <<|x|>"), "a < |endoftext|> << |x|>");
        for kept in ["< 5 mm y > 3 mm", "[18F]FDG", "TI-RADS 4"] {
            assert_eq!(plain(kept), kept);
        }
    }

    /// A GGUF with a byte-level tokenizer: every byte is one token.
    fn byte_gguf() -> Vec<u8> {
        fn string(out: &mut Vec<u8>, s: &str) {
            out.extend((s.len() as u64).to_le_bytes());
            out.extend(s.as_bytes());
        }
        fn strings(out: &mut Vec<u8>, key: &str, values: &[String]) {
            string(out, key);
            out.extend(9u32.to_le_bytes());
            out.extend(8u32.to_le_bytes());
            out.extend((values.len() as u64).to_le_bytes());
            values.iter().for_each(|v| string(out, v));
        }
        // GPT-2's printable stand-in for each byte.
        let mut next = 256u32;
        let tokens: Vec<String> = (0..=255u8)
            .map(|b| {
                let shown = matches!(b, b'!'..=b'~' | 0xA1..=0xAC | 0xAE..=0xFF);
                let code = if shown {
                    u32::from(b)
                } else {
                    next += 1;
                    next - 1
                };
                char::from_u32(code).expect("a valid char").to_string()
            })
            .collect();
        let mut out = b"GGUF".to_vec();
        out.extend(3u32.to_le_bytes());
        out.extend(0u64.to_le_bytes());
        out.extend(4u64.to_le_bytes());
        for (key, value) in [
            ("general.architecture", "whisper"),
            ("tokenizer.ggml.model", "gpt2"),
        ] {
            string(&mut out, key);
            out.extend(8u32.to_le_bytes());
            string(&mut out, value);
        }
        strings(&mut out, "tokenizer.ggml.tokens", &tokens);
        // Encoding needs a merge table; this pair never occurs.
        strings(&mut out, "tokenizer.ggml.merges", &["~ ~".to_string()]);
        out.resize(out.len().next_multiple_of(32), 0);
        out
    }

    #[test]
    fn whisper_drops_the_context_first_and_then_the_last_terms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.gguf");
        std::fs::write(&path, byte_gguf()).unwrap();
        let counter = PromptCounter::open(&path).unwrap();
        let prompt = |terms: usize, context: usize| EnginePrompt {
            vocabulary: vec!["abcdefgh".into(); terms],
            context: Some("x".repeat(context)),
            instruction: None,
        };

        // " abcdefgh, abcdefgh": 1 + 8 + 2 + 8 tokens; " xxxx": 5.
        let all = counter.fit(&prompt(2, 4), 1).unwrap();
        assert_eq!((all.terms, all.own_tokens, all.pack_tokens), (2, 9, 10));
        assert_eq!((all.context_tokens, all.context_cut), (5, false));
        assert_eq!(all.context, "xxxx");

        let trimmed = counter.fit(&prompt(20, 100), 1).unwrap();
        assert_eq!(trimmed.terms, 20);
        assert_eq!(trimmed.context_tokens, WHISPER_PROMPT_TOKENS - 199);
        assert!(trimmed.context_cut);

        let full = counter.fit(&prompt(30, 4), 1).unwrap();
        assert_eq!(full.terms, 22);
        assert!(full.context_cut);
        assert!(full.own_tokens + full.pack_tokens <= WHISPER_PROMPT_TOKENS);
    }
}
