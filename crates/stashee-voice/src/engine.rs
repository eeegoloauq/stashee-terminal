//! TinyASR speech-to-text engine: pure-Rust INT4 Zipformer over
//! Silero VAD with optional automatic spoken-language identification
//! (`tinylid`). Sized for stashee's one job: a dictated utterance in,
//! plain text out.

use std::path::Path;

use anyhow::{Context, Result, anyhow};
use tinyasr::{DEFAULT_BEAM, Event, Models, Options, Session, Transcription, Word, lid};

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

    /// Fixed language if configured (`"en"`, `"ru"`, `"uk"`), or `None`
    /// when set to `"auto"`.
    #[must_use]
    pub fn fixed_language(&self) -> Option<&str> {
        let configured = self.language.trim();
        (!configured.is_empty() && !configured.eq_ignore_ascii_case(AUTO_LANGUAGE))
            .then_some(configured)
    }

    /// Start a live streaming recognition session for `lang`.
    pub fn start_session(&self, lang: &str) -> Result<Session<'_>> {
        Session::new(&self.models, lang, Options::default())
            .map_err(|err| anyhow!("tinyasr: {err}"))
    }

    /// Resolve the recognition language for `samples`: uses the pinned
    /// config value or runs `tinylid` among the model's languages.
    #[must_use]
    pub fn resolve_language(&self, samples: &[f32]) -> String {
        if let Some(configured) = self.fixed_language() {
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
}

/// Accumulates `tinyasr::Event`s from a live [`Session`] into the
/// current preview string (committed sentences + live partial).
#[derive(Default)]
pub struct TranscriptBuffer {
    committed: String,
    partial: String,
}

impl TranscriptBuffer {
    pub fn apply(&mut self, events: &[Event]) {
        for event in events {
            match event {
                Event::Commit(words) => {
                    append_words(&mut self.committed, words);
                    self.partial.clear();
                }
                Event::Replace(words) => {
                    self.committed.clear();
                    append_words(&mut self.committed, words);
                    self.partial.clear();
                }
                Event::Partial { open, tail } => {
                    self.partial.clear();
                    append_words(&mut self.partial, open);
                    append_words(&mut self.partial, tail);
                }
                Event::Eou { .. } => {}
            }
        }
    }

    /// Combined committed + live partial text for the overlay preview.
    #[must_use]
    pub fn preview(&self) -> String {
        match (self.committed.trim(), self.partial.trim()) {
            ("", p) => p.to_owned(),
            (c, "") => c.to_owned(),
            (c, p) => format!("{c} {p}"),
        }
    }

    /// Final text after `Session::finish()`.
    #[must_use]
    pub fn finalize(&self) -> String {
        let text = self.committed.trim();
        if !text.is_empty() {
            return text.to_owned();
        }
        self.partial.trim().to_owned()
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

    #[test]
    fn transcript_buffer_tracks_live_partials_and_commits() {
        let mut buf = TranscriptBuffer::default();
        buf.apply(&[Event::Partial {
            open: vec![word("Hello", false)],
            tail: vec![word("wor", false)],
        }]);
        assert_eq!(buf.preview(), "Hello wor");

        buf.apply(&[Event::Commit(vec![
            word("Hello,", false),
            word("world.", false),
        ])]);
        assert_eq!(buf.preview(), "Hello, world.");

        buf.apply(&[Event::Partial {
            open: vec![word("Next", false)],
            tail: vec![],
        }]);
        assert_eq!(buf.preview(), "Hello, world. Next");

        buf.apply(&[Event::Commit(vec![word("Next.", false)])]);
        assert_eq!(buf.finalize(), "Hello, world. Next.");
    }
}
