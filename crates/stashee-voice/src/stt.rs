//! The transcription worker: one thread that owns the model for the
//! app's life, loading it on demand and dropping it again after a
//! caller-configured stretch of no dictation — the app can stay open
//! for weeks without parking the model's RAM forever. A warm-up message is sent when
//! recording starts, so the seconds of load time overlap with the
//! user still speaking. The GTK side polls the per-job receiver from
//! its frame tick; nothing here blocks the main thread.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};

use crate::engine::{TinyAsrEngine, TranscriptBuffer};
use crate::{Recording, SAMPLE_RATE};

/// In `"auto"` language mode, wait for this much audio (~1.2 s) before
/// running `tinylid` and opening the live streaming session.
const AUTO_LID_SAMPLES: usize = SAMPLE_RATE as usize * 12 / 10;

enum Msg {
    /// Recording just started: get the model loading now.
    Warm,
    /// The idle-unload timeout changed (live config reload); `None`
    /// keeps the model loaded for the app's life.
    SetIdleUnload(Option<Duration>),
    /// The configured language changed (live config reload).
    SetLanguage(String),
    /// Begin a live streaming session; partial/committed previews are
    /// sent on `updates`.
    StartStream {
        updates: Sender<String>,
    },
    /// Append 16 kHz mono f32 samples to the active live stream.
    PushAudio(Vec<f32>),
    /// Finalize the active live stream and return the full-context text.
    FinishStream {
        reply: Sender<Result<String>>,
    },
    /// Abort the active live stream and discard its state.
    CancelStream,
    Job(Job),
}

struct Job {
    recording: Recording,
    reply: Sender<Result<String>>,
}

/// Handle to an active live streaming recognition session. Dropping it
/// without calling [`finish`](Self::finish) cancels the stream on the
/// worker thread.
pub struct LiveStream {
    msgs: Sender<Msg>,
    updates: Receiver<String>,
    finished: bool,
}

impl LiveStream {
    /// Feed newly captured 16 kHz mono f32 audio into the live session.
    pub fn push(&self, samples: Vec<f32>) {
        if !samples.is_empty() {
            let _ = self.msgs.send(Msg::PushAudio(samples));
        }
    }

    /// Return the latest preview text emitted by the worker, if any.
    #[must_use]
    pub fn poll_preview(&self) -> Option<String> {
        let mut latest = None;
        while let Ok(text) = self.updates.try_recv() {
            latest = Some(text);
        }
        latest
    }

    /// Stop streaming, run the final pass, and return a channel for the
    /// final transcript.
    #[must_use]
    pub fn finish(mut self) -> Receiver<Result<String>> {
        self.finished = true;
        let (reply, result) = channel();
        if let Err(err) = self.msgs.send(Msg::FinishStream { reply }) {
            let Msg::FinishStream { reply } = err.0 else {
                return result;
            };
            let _ = reply.send(Err(anyhow!("transcription worker is gone")));
        }
        result
    }
}

impl Drop for LiveStream {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.msgs.send(Msg::CancelStream);
        }
    }
}

pub struct Transcriber {
    msgs: Sender<Msg>,
}

impl Transcriber {
    /// Start the worker and begin loading the model from `model_dir`
    /// immediately. Returns at once. `idle_unload` is how long the
    /// model survives without dictation before being dropped to free
    /// its RAM (`None` = for the app's life) — policy belongs to the
    /// caller's config, this crate just obeys it.
    #[must_use]
    pub fn spawn(model_dir: PathBuf, idle_unload: Option<Duration>, language: String) -> Self {
        let (msgs, inbox) = channel::<Msg>();
        std::thread::spawn(move || worker(&model_dir, &inbox, idle_unload, language));
        let this = Self { msgs };
        this.warm();
        this
    }

    /// Apply a changed idle-unload timeout to the running worker —
    /// the live config-reload path.
    pub fn set_idle_unload(&self, idle_unload: Option<Duration>) {
        let _ = self.msgs.send(Msg::SetIdleUnload(idle_unload));
    }

    /// Apply a changed language (`"auto"` or a language code) to the
    /// running worker — the live config-reload path.
    pub fn set_language(&self, language: String) {
        let _ = self.msgs.send(Msg::SetLanguage(language));
    }

    /// Nudge the worker to (re)load the model — called when recording
    /// starts, so an unloaded model is warm again by the time the
    /// user stops speaking.
    pub fn warm(&self) {
        let _ = self.msgs.send(Msg::Warm);
    }

    /// Start a live streaming session: push audio chunks with
    /// [`LiveStream::push`], poll [`LiveStream::poll_preview`] for live
    /// overlay text, and call [`LiveStream::finish`] when recording
    /// stops.
    #[must_use]
    pub fn start_stream(&self) -> LiveStream {
        let (updates_tx, updates_rx) = channel();
        let _ = self.msgs.send(Msg::StartStream {
            updates: updates_tx,
        });
        LiveStream {
            msgs: self.msgs.clone(),
            updates: updates_rx,
            finished: false,
        }
    }

    /// Queue a recording; the result arrives on the returned channel.
    /// Dropping the receiver discards the result — that is how the UI
    /// cancels a transcription it no longer wants.
    #[must_use]
    pub fn submit(&self, recording: Recording) -> Receiver<Result<String>> {
        let (reply, result) = channel();
        if let Err(err) = self.msgs.send(Msg::Job(Job { recording, reply })) {
            // Worker gone (engine load panicked?) — surface it on the
            // reply channel the caller is about to poll.
            let Msg::Job(Job { reply, .. }) = err.0 else {
                return result;
            };
            let _ = reply.send(Err(anyhow!("transcription worker is gone")));
            return result;
        }
        result
    }
}

fn worker(
    model_dir: &Path,
    inbox: &Receiver<Msg>,
    mut idle_unload: Option<Duration>,
    mut language: String,
) {
    let mut engine: Option<TinyAsrEngine> = None;
    loop {
        let msg = match idle_unload {
            Some(timeout) => match inbox.recv_timeout(timeout) {
                Ok(msg) => msg,
                Err(RecvTimeoutError::Timeout) => {
                    if engine.take().is_some() {
                        // Freed buffers land in malloc arenas, which
                        // keep the pages resident; without the trim
                        // the model's RAM never actually leaves the
                        // process.
                        stashee_pty::trim_malloc();
                        tracing::info!("voice model unloaded after {timeout:?} idle");
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            },
            // Unload disabled: block until the next message. A later
            // SetIdleUnload is itself a message, so re-enabling wakes
            // this arm and the new timeout takes over immediately.
            None => match inbox.recv() {
                Ok(msg) => msg,
                Err(_) => return,
            },
        };
        match msg {
            // A failed load is not cached: the next warm-up retries,
            // so e.g. a repaired model directory heals without a
            // restart.
            Msg::Warm => {
                let _ = ensure_loaded(&mut engine, model_dir, &language);
            }
            Msg::SetIdleUnload(timeout) => idle_unload = timeout,
            Msg::SetLanguage(next) => {
                language = next.clone();
                if let Some(loaded) = engine.as_mut() {
                    loaded.set_language(next);
                }
            }
            Msg::StartStream { updates } => {
                run_stream(
                    &mut engine,
                    model_dir,
                    inbox,
                    updates,
                    &mut idle_unload,
                    &mut language,
                );
            }
            Msg::PushAudio(_) | Msg::CancelStream => {}
            Msg::FinishStream { reply } => {
                let _ = reply.send(Ok(String::new()));
            }
            Msg::Job(job) => {
                let result = ensure_loaded(&mut engine, model_dir, &language).and_then(|engine| {
                    let started = std::time::Instant::now();
                    let result = engine.transcribe(&job.recording.samples_f32());
                    tracing::info!(
                        "transcribed {:.1}s of audio in {:?}",
                        job.recording.duration_secs(),
                        started.elapsed()
                    );
                    result
                });
                let _ = job.reply.send(result); // receiver may have cancelled
            }
        }
    }
}

fn run_stream(
    engine_slot: &mut Option<TinyAsrEngine>,
    model_dir: &Path,
    inbox: &Receiver<Msg>,
    updates: Sender<String>,
    idle_unload: &mut Option<Duration>,
    language: &mut String,
) {
    let engine = match ensure_loaded(engine_slot, model_dir, language) {
        Ok(engine) => engine,
        Err(err) => {
            // Drain until finish/cancel so the UI receives the load error.
            while let Ok(msg) = inbox.recv() {
                match msg {
                    Msg::PushAudio(_) | Msg::Warm => {}
                    Msg::SetIdleUnload(timeout) => *idle_unload = timeout,
                    Msg::SetLanguage(next) => *language = next,
                    Msg::FinishStream { reply } => {
                        let _ = reply.send(Err(err));
                        return;
                    }
                    Msg::CancelStream | Msg::StartStream { .. } => return,
                    Msg::Job(job) => {
                        let _ = job.reply.send(Err(anyhow!("{err:#}")));
                        return;
                    }
                }
            }
            return;
        }
    };

    let mut session = match engine.fixed_language() {
        Some(lang) => match engine.start_session(lang) {
            Ok(session) => Some(session),
            Err(err) => {
                tracing::warn!("voice live session failed to start: {err:#}");
                None
            }
        },
        None => None,
    };
    let mut prebuf: Vec<f32> = Vec::new();
    let mut buf = TranscriptBuffer::default();
    let mut last_preview = String::new();
    let mut total_samples: usize = 0;

    let emit_preview = |buf: &TranscriptBuffer, last: &mut String| {
        let next = buf.preview();
        if next != *last {
            *last = next.clone();
            let _ = updates.send(next);
        }
    };

    while let Ok(msg) = inbox.recv() {
        match msg {
            Msg::Warm => {}
            Msg::SetIdleUnload(timeout) => *idle_unload = timeout,
            Msg::SetLanguage(next) => {
                *language = next;
                // Takes effect on the next session; current session borrows engine.
            }
            Msg::PushAudio(samples) => {
                total_samples += samples.len();
                if let Some(active) = session.as_mut() {
                    let events = active.push(&samples);
                    buf.apply(&events);
                    emit_preview(&buf, &mut last_preview);
                } else {
                    prebuf.extend_from_slice(&samples);
                    if prebuf.len() >= AUTO_LID_SAMPLES {
                        let lang = engine.resolve_language(&prebuf);
                        match engine.start_session(&lang) {
                            Ok(mut active) => {
                                let events = active.push(&prebuf);
                                prebuf.clear();
                                buf.apply(&events);
                                emit_preview(&buf, &mut last_preview);
                                session = Some(active);
                            }
                            Err(err) => {
                                tracing::warn!("voice live session failed: {err:#}");
                            }
                        }
                    }
                }
            }
            Msg::FinishStream { reply } => {
                let started = std::time::Instant::now();
                let result = (|| -> Result<String> {
                    if session.is_none() && !prebuf.is_empty() {
                        let lang = engine.resolve_language(&prebuf);
                        let mut active = engine.start_session(&lang)?;
                        let events = active.push(&prebuf);
                        buf.apply(&events);
                        session = Some(active);
                    }
                    if let Some(mut active) = session.take() {
                        let events = active.finish();
                        buf.apply(&events);
                    }
                    Ok(buf.finalize())
                })();
                tracing::info!(
                    "finalized {:.1}s live audio in {:?}",
                    total_samples as f32 / SAMPLE_RATE as f32,
                    started.elapsed()
                );
                let _ = reply.send(result);
                if let Some(loaded) = engine_slot.as_mut() {
                    loaded.set_language(language.clone());
                }
                return;
            }
            Msg::CancelStream => {
                drop(session);
                if let Some(loaded) = engine_slot.as_mut() {
                    loaded.set_language(language.clone());
                }
                return;
            }
            Msg::StartStream { .. } => {
                drop(session);
                return;
            }
            Msg::Job(job) => {
                let _ = job
                    .reply
                    .send(Err(anyhow!("live voice stream already active")));
            }
        }
    }
}

fn ensure_loaded<'a>(
    engine: &'a mut Option<TinyAsrEngine>,
    model_dir: &Path,
    language: &str,
) -> Result<&'a mut TinyAsrEngine> {
    if engine.is_none() {
        let started = std::time::Instant::now();
        match TinyAsrEngine::load(model_dir, language)
            .with_context(|| format!("loading the voice model from {}", model_dir.display()))
        {
            Ok(loaded) => {
                tracing::info!("voice model loaded in {:?}", started.elapsed());
                *engine = Some(loaded);
            }
            Err(err) => {
                tracing::warn!("voice model failed to load: {err:#}");
                return Err(err);
            }
        }
    }
    engine
        .as_mut()
        .ok_or_else(|| anyhow!("voice engine missing right after loading"))
}
