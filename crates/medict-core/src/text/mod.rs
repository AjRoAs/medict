//! Text post-processing pipeline. Stages operate on [`TextChunk`]s so they can
//! run on streamed fragments: whatever a stage cannot resolve yet (for example
//! a number that might continue in the next fragment) is returned in `carry`
//! and prepended to the next fragment.

pub mod numbers;
pub mod rules;

pub use rules::{Command, LangRules, NumberWords, Unit};

/// A piece of text flowing through the pipeline.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextChunk {
    /// Text that is final for this stage.
    pub text: String,
    /// Unresolved tail the stage hands to the next fragment.
    pub carry: String,
}
