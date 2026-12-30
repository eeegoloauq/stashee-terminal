//! TinyASR speech-to-text engine: pure-Rust INT4 Zipformer over
//! Silero VAD with optional automatic spoken-language identification
//! (`tinylid`). Sized for stashee's one job: a dictated utterance in,
//! plain text out.

use std::path::Path;

use anyhow::{Context, Result, anyhow};
use tinyasr::{DEFAULT_BEAM, Models, Transcription, Word, lid};

use crate::{Backend, Recording};

/// Default language setting: detect spoken language with `tinylid`
/// among the languages supported by the loaded model pack.
pub const AUTO_LANGUAGE: &str = "auto";

/// Fallback language when `tinylid` cannot tell (e.g. very short
/// utterance or low confidence).
const FALLBACK_LANGUAGE: &str = "en";

pub struct TinyAsrEngine {
    models: Models,
    lid: lid::Model,
    language: String,
}

impl TinyAsrEngine {
    /// Load the recognizer, Silero VAD, and language-ID model from `dir`
    /// (the layout of [`crate::model::FILES`]).
    pub fn load(dir: &Path, language: impl Into<String>) -> Result<Self> {
        let asr_path = dir.join(crate::model::ASR_FILE);
        let vad_path = dir.join(crate::model::VAD_FILE);
        let lid_path = dir.join(crate::model::LID_FILE);

        let threads = std::thread::available_parallelism()
            .map_or(2, usize::from)
            .clamp(1, 4);

        let mut models = Models::load_file(&asr_path, &vad_path)
            .map_err(|err| anyhow!("tinyasr: {err}"))
            .with_context(|| format!("loading {}", asr_path.display()))?;
        models.set_threads(threads);

        let vad_bytes =
            std::fs::read(&vad_path).with_context(|| format!("reading {}", vad_path.display()))?;
        let lid_bytes =
            std::fs::read(&lid_path).with_context(|| format!("reading {}", lid_path.display()))?;
        let mut lid = lid::Model::from_bytes(&lid_bytes)
            .map_err(|err| anyhow!("tinylid: {err}"))
            .with_context(|| format!("loading {}", lid_path.display()))?;
        lid.set_vad(&vad_bytes)
            .map_err(|err| anyhow!("tinylid vad: {err}"))?;
        lid.set_threads(threads);

        Ok(Self {
            models,
            lid,
            language: language.into(),
        })
    }

    /// Update the configured language (`"auto"` or a language code like
    /// `"en"`, `"ru"`, `"uk"`). Takes effect on the next transcription.
    pub fn set_language(&mut self, language: String) {
        self.language = language;
    }

    /// 16 kHz mono f32 samples in `[-1, 1]` → transcript.
    pub fn transcribe(&mut self, samples: &[f32]) -> Result<String> {
        let lang = self.resolve_language(samples);
        let mut tx = Transcription::new(&self.models, &lang, DEFAULT_BEAM)
            .map_err(|err| anyhow!("tinyasr: {err}"))?;
        tx.push(samples);
        tx.finish();

        let mut out = String::new();
        for words in tx {
            append_words(&mut out, &words);
        }
        Ok(out.trim().to_owned())
    }

    fn resolve_language(&self, samples: &[f32]) -> String {
        let configured = self.language.trim();
        if !configured.is_empty() && !configured.eq_ignore_ascii_case(AUTO_LANGUAGE) {
            return configured.to_owned();
        }
        let supported = self.models.langs();
        if let Some((detected, confidence)) = self.lid.detect(samples, &supported) {
            tracing::info!("voice language detected: {detected} ({confidence:.2})");
            return detected;
        }
        let fallback = supported
            .iter()
            .copied()
            .find(|&code| code == FALLBACK_LANGUAGE)
            .or_else(|| supported.first().copied())
            .unwrap_or(FALLBACK_LANGUAGE);
        tracing::info!("voice language fallback: {fallback}");
        fallback.to_owned()
    }
}

impl Backend for TinyAsrEngine {
    fn transcribe(&mut self, recording: &Recording) -> Result<String> {
        self.transcribe(&recording.samples_f32())
    }
}

fn append_words(out: &mut String, words: &[Word]) {
    for word in words {
        if word.text.is_empty() {
            continue;
        }
        if !out.is_empty() && !word.join {
            out.push(' ');
        }
        out.push_str(&word.text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, join: bool) -> Word {
        Word {
            text: text.to_owned(),
            start: 0.0,
            end: 0.0,
            join,
        }
    }

    #[test]
    fn append_words_inserts_spaces_unless_joined() {
        let mut out = String::new();
        append_words(
            &mut out,
            &[
                word("Hello,", false),
                word("world!", false),
                word("", false),
                word("foo", false),
                word("-bar", true),
            ],
        );
        assert_eq!(out, "Hello, world! foo-bar");
    }

    #[test]
    fn append_words_separates_consecutive_chunks() {
        let mut out = String::new();
        append_words(&mut out, &[word("First.", false)]);
        append_words(&mut out, &[word("Second.", false)]);
        assert_eq!(out, "First. Second.");
    }
}
