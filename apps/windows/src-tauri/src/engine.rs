//! The Recording → Transcript engine: the Linux Cloud mode pipeline on
//! Windows. The default mic streams to Deepgram while recording; at stop
//! Groq transcribes the whole Recording, and the two Source Transcripts are
//! reconciled by the same voisu-core decision pipeline the Linux daemon runs,
//! then formatted locally exactly as Linux does.
//!
//! The Instant cloud model runs Nari Labs alone, as Linux does.
//!
//! With opt-in Local mode (Windows only, ADR 0014) no audio leaves the PC:
//! the whole Recording goes to the private whisper.cpp worker at stop
//! ([`crate::local`]) and the Transcript is formatted the same way.
//!
//! The engine is one actor task. It reports every lifecycle change as a
//! `recording-state` event and the mic level as `audio-level`, which the
//! overlay (W4) listens to. The final Transcript is pasted into the window
//! that was focused when the Recording started (or only copied, with
//! auto-paste off), and held in memory only so "Last transcript" can copy it
//! when the paste does not land.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use voisu_cloud::dpr_local::render_dpr_local;
use voisu_cloud::{
    CleanupSupervisor, CloudHost, DeepgramProvider, GroqProvider, MergeResultValidator,
    NarilabsProvider,
};
use voisu_core::{
    ActiveCapture, AudioChunk, BoundaryError, BoundaryFuture, BoundaryKind, CancelRegistry,
    CaptureLimit, CapturedAudio, Credential, DEFAULT_RENDERING_POLICY, EnglishEligibilityOutcome,
    INSTANT_KEY_PROMPT, NarilabsFailure, PreparedTranscriptDecision, Provider, ProviderCoordinator,
    ProviderStream, ProviderStreams, ResolvedRecordingLanguages, SecretStore, SourceTranscript,
    Tone, TranscriptProvider, TranscriptValidator, apply_single_provider_fixes, apply_tone,
    sanitize_source_transcripts,
};

use crate::gesture::Action;
use crate::local;
use crate::overlay::{
    self, AUDIO_LEVEL, AudioLevelPayload, RECORDING_STATE, RecordingState as Phase,
    RecordingStatePayload,
};
use crate::platform::capture::{CaptureStartup, CpalCapture, LevelSink};
use crate::platform::delivery::{self, DeliveryTarget};
use crate::platform::secrets::CredentialManagerStore;
use crate::settings::{Mode, Settings};
use crate::vocabulary;

/// Both providers must deliver within this after stop, as on Linux.
const PROVIDER_DEADLINE: Duration = Duration::from_secs(15);
/// Bound on releasing provider streams after a cancel or failure.
const ABORT_DEADLINE: Duration = Duration::from_secs(2);
/// Bound on awaiting dropped streams' cleanup before the next Recording.
const CLEANUP_DRAIN: Duration = Duration::from_secs(2);
/// The language both providers transcribe, the Linux default.
const LANGUAGE: &str = "en";

const KEYS_MISSING: &str = "Add your Groq and Deepgram keys to start dictating.";
/// Local was chosen, but Cloud runs until its model has downloaded.
const KEYS_MISSING_WHILE_DOWNLOADING: &str = "Using Cloud until the model finishes, and Cloud needs your Groq and Deepgram keys. Add them, or wait for the download.";
const INSTANT_KEY_MISSING_WHILE_DOWNLOADING: &str = "Using Cloud until the model finishes, and Instant needs your Nari Labs key. Add it, or wait for the download.";
/// Tells the trigger that the engine finished or refused a Recording.
pub type EndedSink = Arc<dyn Fn(u64) + Send + Sync>;

/// The Windows host for the cloud pipeline: Credential Manager keys and one
/// cleanup supervisor shared by every provider stream.
#[derive(Clone)]
pub struct WindowsCloudHost {
    cleanup: CleanupSupervisor,
    recording_keys: Option<RecordingKeys>,
}

#[derive(Clone)]
struct RecordingKeys {
    deepgram: Credential,
    groq: Credential,
}

impl RecordingKeys {
    fn load() -> Result<Self, BoundaryError> {
        let mut store = CredentialManagerStore;
        Ok(Self {
            groq: store.load(Provider::Groq)?,
            deepgram: store.load(Provider::Deepgram)?,
        })
    }
}

impl CloudHost for WindowsCloudHost {
    fn cleanup(&self) -> &CleanupSupervisor {
        &self.cleanup
    }

    fn load_credential(&self, provider: Provider) -> Result<Credential, BoundaryError> {
        match (&self.recording_keys, provider) {
            (Some(keys), Provider::Deepgram) => Ok(keys.deepgram.clone()),
            (Some(keys), Provider::Groq) => Ok(keys.groq.clone()),
            // Nari Labs is not part of a Windows Recording key pair.
            (None, provider) | (Some(_), provider @ Provider::Narilabs) => {
                CredentialManagerStore.load(provider)
            }
        }
    }

    fn prepare_intent_credential(
        &self,
        cancel: Arc<CancelRegistry>,
    ) -> BoundaryFuture<'static, Credential> {
        Box::pin(async move {
            let cancelled = || {
                BoundaryError::new(
                    BoundaryKind::Validation,
                    "Intent Reconstruction request cancelled",
                )
            };
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            // Credential Manager reads are local and fast; awaiting the
            // blocking task means no preparation work outlives this future.
            let loaded =
                tokio::task::spawn_blocking(|| CredentialManagerStore.load(Provider::Groq)).await;
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            match loaded {
                Ok(Ok(credential)) => Ok(credential),
                _ => Err(BoundaryError::new(
                    BoundaryKind::Validation,
                    "Groq credential unavailable for Intent Reconstruction",
                )),
            }
        })
    }
}

/// The host for an Instant Recording: the Nari Labs key loaded before the
/// mic opened, and the engine's cleanup supervisor. Instant asks for no
/// other key and never runs Intent Reconstruction.
struct InstantHost {
    cleanup: CleanupSupervisor,
    narilabs: Credential,
}

impl CloudHost for InstantHost {
    fn cleanup(&self) -> &CleanupSupervisor {
        &self.cleanup
    }

    fn load_credential(&self, provider: Provider) -> Result<Credential, BoundaryError> {
        match provider {
            Provider::Narilabs => Ok(self.narilabs.clone()),
            _ => Err(BoundaryError::new(
                BoundaryKind::SecretStorage,
                "Instant uses only the Nari Labs key",
            )),
        }
    }

    fn prepare_intent_credential(
        &self,
        _cancel: Arc<CancelRegistry>,
    ) -> BoundaryFuture<'static, Credential> {
        Box::pin(async {
            Err(BoundaryError::new(
                BoundaryKind::Validation,
                "Instant runs no Intent Reconstruction",
            ))
        })
    }
}

/// Deepgram's slot in an Instant Recording, as the Linux daemon's disabled
/// Deepgram: the coordinator takes two streams, and this one opens no
/// network, drops every chunk and completes at once without a Source
/// Transcript, so the coordinator waits on Nari Labs alone.
struct UnusedDeepgram;

const UNUSED_DEEPGRAM: &str = "Deepgram not used by Instant";

impl ProviderStream for UnusedDeepgram {
    fn provider(&self) -> Provider {
        Provider::Deepgram
    }

    fn send_audio(&mut self, _chunk: AudioChunk) -> BoundaryFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn abort(self: Box<Self>) -> BoundaryFuture<'static, ()> {
        Box::pin(async { Ok(()) })
    }

    fn complete(&mut self, _audio: CapturedAudio) -> BoundaryFuture<'_, SourceTranscript> {
        Box::pin(async { Err(BoundaryError::new(BoundaryKind::Provider, UNUSED_DEEPGRAM)) })
    }
}

/// Why a failed Instant Recording failed at Nari Labs. Only provider
/// failures count; one without a Nari runtime message (the Provider
/// Deadline) is unreachable. Nothing falls back to Accurate by itself.
pub fn instant_failure_of(error: &BoundaryError) -> Option<NarilabsFailure> {
    matches!(
        error.kind(),
        BoundaryKind::Provider | BoundaryKind::ProviderAuthentication
    )
    .then(|| {
        NarilabsFailure::from_runtime_message(error.public_message())
            .unwrap_or(NarilabsFailure::Unreachable)
    })
}

/// Engine state the UI reads, in memory only: the last Transcript and the
/// phase of the dictation under way.
#[derive(Default)]
pub struct EngineState {
    last_transcript: Mutex<Option<String>>,
    /// The phase under way and when its Recording started; `None` once it
    /// ends.
    phase: Mutex<Option<(Phase, Instant)>>,
    /// Why the last Instant Recording failed at Nari Labs.
    instant_failure: Mutex<Option<NarilabsFailure>>,
}

pub fn instant_failure(app: &AppHandle) -> Option<NarilabsFailure> {
    *app.try_state::<EngineState>()?
        .instant_failure
        .lock()
        .unwrap()
}

/// Tells the window only when the failure changed.
pub fn set_instant_failure(app: &AppHandle, failure: Option<NarilabsFailure>) {
    let Some(engine) = app.try_state::<EngineState>() else {
        return;
    };
    let changed =
        std::mem::replace(&mut *engine.instant_failure.lock().unwrap(), failure) != failure;
    if changed {
        let _ = app.emit(crate::STATE_CHANGED, ());
    }
}

/// The dictation under way, so a window opened during one starts from it.
#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhaseNow {
    pub state: Phase,
    /// Milliseconds since the Recording started.
    pub elapsed_ms: u64,
}

pub fn current_phase(app: &AppHandle) -> Option<PhaseNow> {
    let engine = app.try_state::<EngineState>()?;
    let (state, since) = (*engine.phase.lock().unwrap())?;
    Some(PhaseNow {
        state,
        elapsed_ms: u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// The phase under way after `state` is reported. Hands-free and processing
/// continue the Recording already running; a terminal state ends it.
fn next_phase(
    prev: Option<(Phase, Instant)>,
    state: Phase,
    now: Instant,
) -> Option<(Phase, Instant)> {
    match state {
        Phase::Idle | Phase::Done | Phase::Copied | Phase::Error => None,
        Phase::Starting | Phase::Recording => Some((state, now)),
        Phase::HandsFree | Phase::Processing => Some((state, prev.map_or(now, |(_, since)| since))),
    }
}

#[tauri::command]
pub fn last_transcript(state: tauri::State<'_, EngineState>) -> Option<String> {
    state.last_transcript.lock().unwrap().clone()
}

/// Starts the engine actor and returns the sender the trigger drives it with.
pub fn start(app: &AppHandle, ended: EndedSink) -> UnboundedSender<Action> {
    app.manage(EngineState::default());
    let keep_ready = || {
        app.state::<crate::AppState>()
            .settings
            .lock()
            .unwrap()
            .keep_mic_ready
    };
    let microphone = CpalCapture::new(keep_ready());
    let ready_mic = microphone.ready_mic();
    app.manage(ready_mic.clone());
    // A choice saved before the handle was managed still applies.
    ready_mic.set_mode(keep_ready());
    let (tx, rx) = mpsc::unbounded_channel();
    let engine = Engine {
        app: app.clone(),
        host: WindowsCloudHost {
            cleanup: CleanupSupervisor::new(),
            recording_keys: None,
        },
        microphone,
        ended,
        instant: AtomicBool::new(false),
    };
    tauri::async_runtime::spawn(engine.run(rx));
    tx
}

struct Engine {
    app: AppHandle,
    host: WindowsCloudHost,
    microphone: CpalCapture,
    ended: EndedSink,
    /// The Recording under way runs Instant. One Recording at a time: set as
    /// its route is chosen, read until it settles.
    instant: AtomicBool,
}

/// How the capture phase of a Recording ended.
enum Outcome {
    Stop(Option<CaptureLimit>),
    Cancel,
    Failed(BoundaryError),
}

enum RecordingAudio {
    Live(Box<dyn ActiveCapture>),
    Stopped(CapturedAudio),
}

/// What the capture phase leaves for the processing phase.
enum Captured {
    /// Nothing left to do; the state is already reported.
    Done,
    Process {
        audio: RecordingAudio,
        providers: Backend,
        limit: Option<CaptureLimit>,
        target: DeliveryTarget,
        /// The boost words this Recording's providers started with, so
        /// reconcile sees the same list.
        vocabulary: Vec<String>,
        /// The Tone as this Recording started.
        tone: Tone,
    },
    /// Cancelled (`None`) or failed: release the mic and provider streams.
    Abort {
        capture: Box<dyn ActiveCapture>,
        providers: Backend,
        error: Option<BoundaryError>,
    },
}

/// Who transcribes this Recording.
enum Backend {
    /// Deepgram live and Groq at stop.
    Cloud(ProviderCoordinator),
    /// Nari Labs live, alone, beside [`UnusedDeepgram`].
    Instant(ProviderCoordinator),
    /// The resident Local worker, bound when the Recording was admitted and
    /// loaded before it stops.
    Local(local::LocalRecording),
}

/// What a Recording needs before the mic opens: the Cloud keys, or the
/// Local worker and a model.
enum Route {
    Cloud(RecordingKeys),
    /// The Nari Labs key.
    Instant(Credential),
    Local(local::LocalRecording),
}

impl Engine {
    async fn run(self, mut actions: UnboundedReceiver<Action>) {
        self.emit_state(Phase::Idle, None);
        while let Some(action) = actions.recv().await {
            match action {
                Action::Start { id, hotkey_at } => {
                    let captured = self.record(id, hotkey_at, &mut actions).await;
                    // The gesture is free as soon as capture ends, so Esc and
                    // the chord are not swallowed while this one processes.
                    (self.ended)(id);
                    while_busy(self.settle(id, captured), &mut actions, &self.ended).await;
                    // Dropped streams finish tearing down before the next
                    // Recording can start.
                    let drain = self.host.cleanup.drain(CLEANUP_DRAIN);
                    if !while_busy(drain, &mut actions, &self.ended).await {
                        tracing::warn!("provider cleanup still running");
                    }
                }
                other => tracing::debug!(?other, "no Recording to act on"),
            }
        }
    }

    /// The capture phase: opens the mic and providers and streams until the
    /// trigger or the capture ends it.
    async fn record(
        &self,
        id: u64,
        hotkey_at: Instant,
        actions: &mut UnboundedReceiver<Action>,
    ) -> Captured {
        // First, before any Voisu window (settings on missing keys) can take
        // focus: the Transcript goes where the user was typing.
        let target = DeliveryTarget::capture();
        // A tray preview still playing must not hide or feed this session's
        // capsule.
        let stopped_preview = overlay::end_preview();
        let startup = Arc::new(CaptureStartup::default());
        let mut providers_started = None;
        let mut trigger = StartupTrigger::new(id, actions, &self.ended);
        let settings = self.settings();
        let instant = settings.runs_instant();
        self.instant.store(instant, Ordering::Relaxed);
        let route = match settings.mode.effective() {
            // Starts the worker unless it is loaded for this tier already.
            Mode::Local => match local::admit(&self.app) {
                Ok(recording) => Some(Some(Route::Local(recording))),
                Err(error) => {
                    tracing::info!(id, ?error, "Recording refused: Local mode not ready");
                    self.emit_state(Phase::Error, Some(error.message().to_owned()));
                    local::report(&self.app, error);
                    startup.log(id, hotkey_at, None);
                    return Captured::Done;
                }
            },
            Mode::Cloud if instant => tokio::select! {
                biased;
                () = trigger.until_end() => None,
                result = load_instant_key() => Some(result.map(Route::Instant)),
            },
            Mode::Cloud => tokio::select! {
                biased;
                () = trigger.until_end() => None,
                result = load_recording_keys() => Some(result.map(Route::Cloud)),
            },
        };
        let route = match route {
            Some(Some(route)) => route,
            Some(None) => {
                tracing::info!(id, "Recording refused: keys missing");
                let message = match (local::cloud_until_downloaded(&self.app), instant) {
                    (true, true) => INSTANT_KEY_MISSING_WHILE_DOWNLOADING,
                    (true, false) => KEYS_MISSING_WHILE_DOWNLOADING,
                    // Instant was chosen but its Nari Labs key is gone.
                    (false, true) => INSTANT_KEY_PROMPT,
                    (false, false) => KEYS_MISSING,
                };
                self.emit_state(Phase::Error, Some(message.to_owned()));
                crate::show_settings(&self.app);
                startup.log(id, hotkey_at, None);
                return Captured::Done;
            }
            None => {
                startup.log(id, hotkey_at, None);
                // Cancelled before anything was shown: a preview this press
                // stopped (its dim bars, say) must not stay on the pill.
                if stopped_preview {
                    self.emit_state(Phase::Idle, None);
                }
                return Captured::Done;
            }
        };
        let started = start_recording(
            self.microphone
                .begin(id, self.level_sink(), Arc::clone(&startup)),
            async {
                let vocabulary = vocabulary::normalize(&settings.boost_words);
                let backend = match route {
                    Route::Cloud(keys) => {
                        local::note_cloud_fallback(&self.app);
                        let streams = self.start_providers(id, &vocabulary, keys)?;
                        Backend::Cloud(ProviderCoordinator::start(
                            PROVIDER_DEADLINE,
                            ABORT_DEADLINE,
                            streams,
                        ))
                    }
                    Route::Instant(key) => {
                        local::note_cloud_fallback(&self.app);
                        let streams = self.start_instant(id, &vocabulary, key)?;
                        Backend::Instant(ProviderCoordinator::start(
                            PROVIDER_DEADLINE,
                            ABORT_DEADLINE,
                            streams,
                        ))
                    }
                    Route::Local(recording) => Backend::Local(recording),
                };
                providers_started = Some(Instant::now());
                Ok((backend, vocabulary, settings.tone))
            },
            startup.opening_cold(),
            |phase| self.emit_state(phase, None),
            &mut trigger,
        )
        .await;
        startup.log(id, hotkey_at, providers_started);
        let confirmed = trigger.confirmed();
        let (audio, (mut providers, vocabulary, tone)) = match started {
            Ok(Some(started)) => started,
            Ok(None) => {
                self.emit_state(Phase::Idle, None);
                return Captured::Done;
            }
            Err(error) => {
                self.fail(id, &error);
                return Captured::Done;
            }
        };
        let mut capture = match audio {
            RecordingAudio::Live(capture) => capture,
            RecordingAudio::Stopped(_) => {
                return Captured::Process {
                    audio,
                    providers,
                    limit: None,
                    target,
                    vocabulary,
                    tone,
                };
            }
        };
        match self
            .pump(id, &mut capture, &mut providers, actions, confirmed)
            .await
        {
            Outcome::Stop(limit) => Captured::Process {
                audio: RecordingAudio::Live(capture),
                providers,
                limit,
                target,
                vocabulary,
                tone,
            },
            Outcome::Cancel => {
                tracing::info!(id, "Recording cancelled");
                Captured::Abort {
                    capture,
                    providers,
                    error: None,
                }
            }
            Outcome::Failed(error) => Captured::Abort {
                capture,
                providers,
                error: Some(error),
            },
        }
    }

    /// The processing phase: a Transcript from a stopped Recording, or the
    /// teardown of a cancelled or failed one.
    async fn settle(&self, id: u64, captured: Captured) {
        let (audio, providers, limit, target, vocabulary, tone) = match captured {
            Captured::Done => return,
            Captured::Abort {
                capture,
                providers,
                error,
            } => {
                abort(capture, providers).await;
                return match error {
                    Some(error) => self.fail(id, &error),
                    None => self.emit_state(Phase::Idle, None),
                };
            }
            Captured::Process {
                audio,
                providers,
                limit,
                target,
                vocabulary,
                tone,
            } => (audio, providers, limit, target, vocabulary, tone),
        };
        let audio = match audio {
            RecordingAudio::Live(mut capture) => {
                self.emit_state(Phase::Processing, None);
                match capture.finish().await {
                    Ok(audio) => audio,
                    Err(error) => {
                        abort(capture, providers).await;
                        return self.fail(id, &error);
                    }
                }
            }
            RecordingAudio::Stopped(audio) => audio,
        };
        let audio = match limit {
            Some(limit) => audio.with_truncation(limit),
            None => audio,
        };
        match self.decide(providers, audio, vocabulary).await {
            Ok(text) => {
                if self.instant.load(Ordering::Relaxed) {
                    set_instant_failure(&self.app, None);
                }
                let text = apply_tone(&text, tone);
                tracing::info!(id, chars = text.chars().count(), "Transcript ready");
                // Stored first: "Last transcript" + Copy is the fallback
                // whenever the paste does not land.
                *self
                    .app
                    .state::<EngineState>()
                    .last_transcript
                    .lock()
                    .unwrap() = Some(text.clone());
                let _ = self.app.emit(crate::STATE_CHANGED, ());
                if self.deliver(id, target, text).await {
                    // On macOS the result can arrive before clipboard restore.
                    // This hook counts toward the star prompt and may send a
                    // notification. It leaves the clipboard and focus alone.
                    crate::dictation_delivered(&self.app);
                }
            }
            Err(error) => self.fail(id, &error),
        }
    }

    /// Pastes the Transcript into `target`, or with auto-paste off only puts
    /// it on the clipboard. Delivery blocks and pumps its own messages, so it
    /// runs on a blocking thread, which on macOS may keep the user's
    /// clipboard parked a little after the result arrives here. Returns
    /// whether the Transcript was delivered: pasted, or left on the
    /// clipboard for the user to paste.
    async fn deliver(&self, id: u64, target: DeliveryTarget, text: String) -> bool {
        if !self.settings().auto_paste {
            let copied = tokio::task::spawn_blocking(move || delivery::copy(&text)).await;
            let message = match copied {
                Ok(Ok(())) => {
                    self.emit_state(Phase::Done, Some(delivery::COPIED.to_owned()));
                    return true;
                }
                Ok(Err(error)) => {
                    tracing::warn!(id, %error, "copy failed");
                    Some(error.to_string())
                }
                Err(_) => Some("Couldn't copy the Transcript".to_owned()),
            };
            return self.delivered(message);
        }
        let (settled, result) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            delivery::deliver(&target, &text, |result| {
                let _ = settled.send(result);
            });
        });
        match result.await {
            Ok(result) => {
                let (state, message) = delivery::overlay_state(&result);
                self.emit_state(state, message);
                matches!(state, Phase::Done | Phase::Copied)
            }
            Err(_) => {
                tracing::warn!(id, "delivery task ended without a result");
                self.delivered(Some("Couldn't paste the Transcript".to_owned()))
            }
        }
    }

    /// Success unless there is something to tell the user; returns whether
    /// it was a success.
    fn delivered(&self, message: Option<String>) -> bool {
        match message {
            None => {
                self.emit_state(Phase::Done, None);
                true
            }
            Some(message) => {
                self.emit_state(Phase::Error, Some(message));
                false
            }
        }
    }

    fn settings(&self) -> Settings {
        let state = self.app.state::<crate::AppState>();
        let settings = state.settings.lock().unwrap();
        settings.clone()
    }

    /// Streams capture chunks to Deepgram (Cloud) until the trigger stops or cancels
    /// the Recording, the capture ends, or something fails. Mirrors the
    /// Linux `capture_pump`: actions are always observed, even while a chunk
    /// send is stalled. Until the gesture `confirmed` the press is a
    /// Recording, its audio stays in an [`AudioGate`]: a single tap is
    /// cancelled with none of it sent. A Stop needs no flush: completion
    /// sends the unstreamed tail.
    async fn pump(
        &self,
        id: u64,
        capture: &mut Box<dyn ActiveCapture>,
        providers: &mut Backend,
        actions: &mut UnboundedReceiver<Action>,
        confirmed: bool,
    ) -> Outcome {
        let mut gate = AudioGate::new(confirmed);
        loop {
            let Some(chunk) = gate.next_to_send() else {
                let chunk = tokio::select! {
                    biased;
                    action = actions.recv() => match self.on_action(id, action, &mut gate) {
                        Some(outcome) => return outcome,
                        None => continue,
                    },
                    chunk = capture.next_chunk() => chunk,
                };
                match chunk {
                    Ok(Some(chunk)) => gate.push(chunk),
                    // The capture hit its byte cap.
                    Ok(None) => return Outcome::Stop(None),
                    Err(error) if error.kind() == BoundaryKind::RecordingDeadline => {
                        tracing::info!(id, "Recording Deadline reached");
                        return Outcome::Stop(Some(CaptureLimit::RecordingDeadline));
                    }
                    Err(error) => return Outcome::Failed(error),
                }
                continue;
            };
            // Local hears the whole Recording at stop; the capture keeps it.
            let (Backend::Cloud(providers) | Backend::Instant(providers)) = providers else {
                continue;
            };
            let send = providers.stream_audio(chunk);
            tokio::pin!(send);
            loop {
                tokio::select! {
                    biased;
                    action = actions.recv() => {
                        if let Some(outcome) = self.on_action(id, action, &mut gate) {
                            return outcome;
                        }
                    }
                    sent = &mut send => match sent {
                        Ok(()) => break,
                        Err(error) => return Outcome::Failed(error),
                    },
                }
            }
        }
    }

    /// Applies a trigger action during Recording `id`. Returns how the
    /// capture phase ends, if this action ends it.
    fn on_action(&self, id: u64, action: Option<Action>, gate: &mut AudioGate) -> Option<Outcome> {
        match recording_action(id, action, &self.ended)? {
            TriggerAction::Held => {
                gate.confirm();
                None
            }
            TriggerAction::HandsFree => {
                gate.confirm();
                self.emit_state(Phase::HandsFree, None);
                None
            }
            TriggerAction::Stop => Some(Outcome::Stop(None)),
            TriggerAction::Cancel => Some(Outcome::Cancel),
        }
    }

    /// Starts both providers biased toward `vocabulary`, within the same
    /// keyterm and prompt budgets as Linux.
    fn start_providers(
        &self,
        id: u64,
        vocabulary: &[String],
        keys: RecordingKeys,
    ) -> Result<ProviderStreams, BoundaryError> {
        let host = WindowsCloudHost {
            cleanup: self.host.cleanup.clone(),
            recording_keys: Some(keys),
        };
        let mut deepgram = DeepgramProvider::with_keyterms_and_language(
            host.clone(),
            vocabulary::deepgram_keyterms(vocabulary),
            LANGUAGE.to_owned(),
        );
        let mut groq = GroqProvider::with_prompt_and_language(
            host,
            vocabulary::whisper_prompt(vocabulary),
            LANGUAGE.to_owned(),
        );
        let deepgram = deepgram.start(id)?;
        // On partial failure, Deepgram's Drop cancels synchronously and
        // hands its WebSocket task to the engine's cleanup supervisor.
        let groq = groq.start(id)?;
        Ok(ProviderStreams { deepgram, groq })
    }

    /// Starts Nari Labs alone with the boost words as its session prompt,
    /// the glossary Groq gets on Accurate and Nari gets on Linux.
    fn start_instant(
        &self,
        id: u64,
        vocabulary: &[String],
        key: Credential,
    ) -> Result<ProviderStreams, BoundaryError> {
        let host = InstantHost {
            cleanup: self.host.cleanup.clone(),
            narilabs: key,
        };
        let mut narilabs = NarilabsProvider::with_prompt_and_language(
            host,
            vocabulary::whisper_prompt(vocabulary),
            LANGUAGE.to_owned(),
        );
        Ok(ProviderStreams {
            deepgram: Box::new(UnusedDeepgram),
            groq: narilabs.start(id)?,
        })
    }

    /// The Linux live decision path with local formatting and no cloud
    /// formatter: complete both providers, sanitize, validate, reconstruct
    /// when the validator asks for it, then format locally (see
    /// [`format_locally`]). The boost words are both the user vocabulary and
    /// the whole dictionary: Windows has no built-in terms.
    async fn decide(
        &self,
        providers: Backend,
        audio: voisu_core::CapturedAudio,
        vocabulary: Vec<String>,
    ) -> Result<String, BoundaryError> {
        let providers = match providers {
            Backend::Cloud(providers) => providers,
            Backend::Instant(providers) => {
                return self.decide_instant(providers, audio, &vocabulary).await;
            }
            Backend::Local(recording) => {
                return self.decide_local(recording, audio, &vocabulary).await;
            }
        };
        let completed = providers.complete_with_timings(audio).await?;
        for failure in &completed.provider_failures {
            tracing::warn!(?failure, "provider did not contribute");
        }
        let mut validator = MergeResultValidator::intent_reconstruction(self.host.clone());
        validator.set_word_confidences(completed.word_confidences);
        validator.set_user_vocabulary(vocabulary.clone());
        validator.set_dictionary_terms(vocabulary.clone());
        let sources = sanitize_source_transcripts(completed.sources);
        let decision = match validator.prepare(sources.clone()).await? {
            PreparedTranscriptDecision::Ready(decision) => decision,
            PreparedTranscriptDecision::Reconstruct(attempt) => {
                validator.reconstruct(attempt).await?
            }
        };
        Ok(format_locally(decision.transcript.0, &sources, &vocabulary))
    }

    /// The Linux single-provider path. Nari Labs reads its prompt back on
    /// room noise, so a Recording without speech ends here first, by the
    /// gate Local uses.
    async fn decide_instant(
        &self,
        providers: ProviderCoordinator,
        audio: voisu_core::CapturedAudio,
        vocabulary: &[String],
    ) -> Result<String, BoundaryError> {
        if !local::has_speech(audio.pcm_s16le_mono_16khz()) {
            if let Err(error) = providers.abort().await {
                tracing::warn!(diagnostic = error.diagnostic(), "Instant abort failed");
            }
            return Err(BoundaryError::new(
                BoundaryKind::SilentRecording,
                "the speech check heard no speech",
            ));
        }
        let completed = providers.complete_with_timings(audio).await?;
        for failure in &completed.provider_failures {
            if failure.provider != Provider::Deepgram {
                tracing::warn!(?failure, "provider did not contribute");
            }
        }
        let mut validator = MergeResultValidator::source_only();
        validator.set_word_confidences(completed.word_confidences);
        validator.set_user_vocabulary(vocabulary.to_vec());
        validator.set_dictionary_terms(vocabulary.to_vec());
        let sources = sanitize_source_transcripts(completed.sources);
        let decision = match validator.prepare(sources.clone()).await? {
            PreparedTranscriptDecision::Ready(decision) => decision,
            PreparedTranscriptDecision::Reconstruct(attempt) => {
                validator.reconstruct(attempt).await?
            }
        };
        let text = apply_single_provider_fixes(&decision.transcript.0);
        Ok(format_locally(text, &sources, vocabulary))
    }

    /// The Local path: a silent Recording ends here, as on Linux; anything
    /// else goes whole to the resident worker within
    /// [`local::decode_deadline`], biased toward the boost words, then
    /// through the Linux Local text pipeline ([`local::finish_transcript`]).
    /// No text is a silent Recording.
    async fn decide_local(
        &self,
        mut recording: local::LocalRecording,
        audio: voisu_core::CapturedAudio,
        vocabulary: &[String],
    ) -> Result<String, BoundaryError> {
        let pcm = audio.pcm_s16le_mono_16khz().to_vec();
        if !local::has_speech(&pcm) {
            return Err(BoundaryError::new(
                BoundaryKind::SilentRecording,
                "Recording contained no speech above the silence floor",
            ));
        }
        let resident = match recording.resident().await {
            Ok(resident) => resident,
            Err(error) => {
                local::report(&self.app, error);
                return Err(error.into_boundary("Local worker unavailable"));
            }
        };
        let ready = matches!(resident.state(), local::worker::State::Ready { .. });
        let deadline = local::decode_deadline(pcm.len(), ready);
        let prompt = vocabulary::whisper_prompt(vocabulary);
        let prompt = voisu_core::local_wire::is_valid_prompt(&prompt).then_some(prompt);
        let started = Instant::now();
        // Past the deadline the worker is killed if it is decoding this
        // Recording, and the resident starts a fresh one.
        let heard = match resident.transcribe(pcm, prompt, deadline).await {
            Ok(heard) => heard,
            Err(failure) => {
                local::report(&self.app, failure.error);
                return Err(failure.error.into_boundary(failure.diagnostic));
            }
        };
        let (tier, device) = match resident.state() {
            local::worker::State::Ready { tier, device } => (tier, device),
            _ => (resident.tier(), "unknown".to_owned()),
        };
        tracing::info!(
            ms = started.elapsed().as_millis() as u64,
            tier = tier.name(),
            device,
            "Local transcription"
        );
        heard
            .and_then(|text| local::finish_transcript(&text, vocabulary))
            .ok_or_else(|| BoundaryError::new(BoundaryKind::SilentRecording, "no words heard"))
    }

    fn fail(&self, id: u64, error: &BoundaryError) {
        // Diagnostics never carry Transcript text or key material.
        tracing::warn!(id, kind = ?error.kind(), diagnostic = error.diagnostic(), "Recording failed");
        if self.instant.load(Ordering::Relaxed)
            && let Some(failure) = instant_failure_of(error)
        {
            tracing::info!(id, ?failure, "Instant failed at Nari Labs");
            set_instant_failure(&self.app, Some(failure));
            self.emit_state(Phase::Error, Some(failure.runtime_message().to_owned()));
            return;
        }
        match error.kind() {
            // Nothing worth reporting: an accidental or silent press.
            BoundaryKind::EmptyRecording
            | BoundaryKind::TooShortRecording
            | BoundaryKind::SilentRecording => self.emit_state(Phase::Idle, None),
            _ => self.emit_state(Phase::Error, Some(error.public_message().to_owned())),
        }
    }

    fn emit_state(&self, state: Phase, message: Option<String>) {
        {
            let engine = self.app.state::<EngineState>();
            let mut phase = engine.phase.lock().unwrap();
            *phase = next_phase(*phase, state, Instant::now());
        }
        if let Some(tray) = self.app.state::<crate::AppState>().tray.get() {
            match state {
                // Not "recording" before the first audio: nothing is heard yet.
                Phase::Starting => tray.set_status("Voisu: opening the microphone…"),
                Phase::Recording | Phase::HandsFree => tray.set_status("Voisu: recording…"),
                Phase::Processing => tray.set_status("Voisu: transcribing…"),
                Phase::Idle | Phase::Done | Phase::Copied | Phase::Error => {
                    tray.set_ready(local::dictation_ready(&self.app))
                }
            }
        }
        let _ = self
            .app
            .emit(RECORDING_STATE, RecordingStatePayload { state, message });
    }

    fn level_sink(&self) -> LevelSink {
        let app = self.app.clone();
        Arc::new(move |level| {
            let _ = app.emit(AUDIO_LEVEL, AudioLevelPayload { level });
        })
    }
}

async fn load_instant_key() -> Option<Credential> {
    tokio::task::spawn_blocking(|| CredentialManagerStore.load(Provider::Narilabs))
        .await
        .ok()?
        .ok()
}

async fn load_recording_keys() -> Option<RecordingKeys> {
    tokio::task::spawn_blocking(RecordingKeys::load)
        .await
        .ok()?
        .ok()
}

enum TriggerAction {
    Stop,
    Cancel,
    /// The press is a Recording, not a tap; it keeps recording.
    Held,
    HandsFree,
}

/// A Recording's audio, held in the process until the gesture shows the
/// press is a Recording: held past `MIN_HOLD`, a double tap or a Stop. A
/// single tap is cancelled before a byte of it, or of the ready mic's
/// pre-roll, reaches a provider.
struct AudioGate {
    confirmed: bool,
    held: VecDeque<AudioChunk>,
}

impl AudioGate {
    fn new(confirmed: bool) -> Self {
        Self {
            confirmed,
            held: VecDeque::new(),
        }
    }

    fn confirm(&mut self) {
        self.confirmed = true;
    }

    fn push(&mut self, chunk: AudioChunk) {
        self.held.push_back(chunk);
    }

    /// The next chunk that may leave the process, oldest first.
    fn next_to_send(&mut self) -> Option<AudioChunk> {
        if self.confirmed {
            self.held.pop_front()
        } else {
            None
        }
    }
}

fn recording_action(id: u64, action: Option<Action>, ended: &EndedSink) -> Option<TriggerAction> {
    match action {
        None => Some(TriggerAction::Cancel),
        Some(Action::Held(current)) if current == id => Some(TriggerAction::Held),
        Some(Action::HandsFree(current)) if current == id => Some(TriggerAction::HandsFree),
        Some(Action::Stop(current)) if current == id => Some(TriggerAction::Stop),
        Some(Action::Cancel(current)) if current == id => Some(TriggerAction::Cancel),
        Some(Action::Start { id: other, .. }) => {
            ended(other);
            None
        }
        Some(stale) => {
            tracing::debug!(?stale, id, "stale trigger action");
            None
        }
    }
}

struct StartupTrigger<'a> {
    id: u64,
    actions: &'a mut UnboundedReceiver<Action>,
    ended: &'a EndedSink,
    held: bool,
    hands_free: bool,
}

impl<'a> StartupTrigger<'a> {
    fn new(id: u64, actions: &'a mut UnboundedReceiver<Action>, ended: &'a EndedSink) -> Self {
        Self {
            id,
            actions,
            ended,
            held: false,
            hands_free: false,
        }
    }

    /// Whether the gesture has shown this press is a Recording, not a tap.
    fn confirmed(&self) -> bool {
        self.held || self.hands_free
    }

    async fn next(&mut self) -> TriggerAction {
        loop {
            match recording_action(self.id, self.actions.recv().await, self.ended) {
                // Remembered for the pump; startup carries on as before.
                Some(TriggerAction::Held) => self.held = true,
                Some(action) => {
                    if matches!(action, TriggerAction::HandsFree) {
                        self.hands_free = true;
                    }
                    return action;
                }
                None => {}
            }
        }
    }

    async fn until_end(&mut self) {
        while matches!(self.next().await, TriggerAction::HandsFree) {}
    }
}

/// Provider setup starts as soon as the capture worker is in flight. Keep
/// polling the Trigger Key while either branch is pending.
/// `cold` resolves when the capture opens the microphone itself; until the
/// first audio the overlay then shows `Starting`. A ready stream skips it.
async fn start_recording<P>(
    capture: impl Future<Output = Result<Box<dyn ActiveCapture>, BoundaryError>>,
    providers: impl Future<Output = Result<P, BoundaryError>>,
    cold: impl Future<Output = ()>,
    mut emit: impl FnMut(Phase),
    trigger: &mut StartupTrigger<'_>,
) -> Result<Option<(RecordingAudio, P)>, BoundaryError> {
    tokio::pin!(capture, providers, cold);
    let mut opened: Option<Box<dyn ActiveCapture>> = None;
    let mut ready_providers = None;
    let mut starting = false;
    loop {
        tokio::select! {
            biased;
            action = trigger.next() => match action {
                TriggerAction::Cancel => return Ok(None),
                TriggerAction::Stop => {
                    let Some(mut capture) = opened else { return Ok(None) };
                    // Stop the mic before waiting for providers. Their completion
                    // path sends the full PCM when no chunks were streamed live.
                    let finish = async {
                        let audio = capture.finish().await?;
                        emit(Phase::Processing);
                        let providers = match ready_providers {
                            Some(providers) => providers,
                            None => providers.await?,
                        };
                        Ok(Some((RecordingAudio::Stopped(audio), providers)))
                    };
                    return while_busy(finish, trigger.actions, trigger.ended).await;
                }
                TriggerAction::HandsFree if opened.is_some() => emit(Phase::HandsFree),
                // `next` keeps Held to itself.
                TriggerAction::HandsFree | TriggerAction::Held => {}
            },
            result = &mut capture, if opened.is_none() => {
                opened = Some(result?);
                emit(Phase::Recording);
                if trigger.hands_free {
                    emit(Phase::HandsFree);
                }
            },
            () = &mut cold, if opened.is_none() && !starting => {
                starting = true;
                emit(Phase::Starting);
            },
            result = &mut providers, if ready_providers.is_none() => ready_providers = Some(result?),
        }
        if opened.is_some() && ready_providers.is_some() {
            return Ok(opened.map(RecordingAudio::Live).zip(ready_providers));
        }
    }
}

/// Local formatting, exactly as the Linux daemon delivers it with
/// `VOISU_ENABLE_DPR` on and no cloud formatter: spoken "new line" and "new
/// paragraph" become line breaks, and spoken marks, quotes, and first/second
/// lists are organized, in the default rendering policy (Windows has no
/// setting for it). Like Linux, only an English-eligible Recording is
/// formatted; anything else, or no Source Transcript with text, keeps the
/// validated Transcript as it is.
fn format_locally(
    validated: String,
    sources: &[SourceTranscript],
    vocabulary: &[String],
) -> String {
    let languages = ResolvedRecordingLanguages::new(vec![
        (Provider::Groq, LANGUAGE.to_owned()),
        (Provider::Deepgram, LANGUAGE.to_owned()),
    ]);
    if languages.english_eligibility() != EnglishEligibilityOutcome::Eligible {
        return validated;
    }
    render_dpr_local(&validated, sources, vocabulary, DEFAULT_RENDERING_POLICY).unwrap_or(validated)
}

/// Runs `work` while refusing every trigger action, so a chord pressed
/// during processing is ended at once instead of replaying as a late,
/// empty Recording once this one finishes.
async fn while_busy<F: Future>(
    work: F,
    actions: &mut UnboundedReceiver<Action>,
    ended: &EndedSink,
) -> F::Output {
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            output = &mut work => return output,
            Some(action) = actions.recv() => {
                if let Action::Start { id, .. } = action {
                    tracing::debug!(id, "Recording refused: still processing");
                    ended(id);
                }
            }
        }
    }
}

async fn abort(capture: Box<dyn ActiveCapture>, providers: Backend) {
    let providers = async {
        match providers {
            Backend::Cloud(providers) | Backend::Instant(providers) => providers.abort().await,
            // The resident worker stays loaded for the next Recording.
            Backend::Local(_) => Ok(()),
        }
    };
    let (capture, providers) = tokio::join!(capture.abort(), providers);
    if let Err(error) = capture.and(providers) {
        tracing::warn!(diagnostic = error.diagnostic(), "Recording cleanup failed");
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::task::Poll;

    use super::*;

    /// A Nari Labs stand-in that hears `text`, or fails as the real adapter
    /// does: with its category's runtime message as the public error.
    struct FakeNari(Result<&'static str, NarilabsFailure>);

    impl ProviderStream for FakeNari {
        fn provider(&self) -> Provider {
            Provider::Narilabs
        }

        fn send_audio(&mut self, _chunk: AudioChunk) -> BoundaryFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn abort(self: Box<Self>) -> BoundaryFuture<'static, ()> {
            Box::pin(async { Ok(()) })
        }

        fn complete(&mut self, _audio: CapturedAudio) -> BoundaryFuture<'_, SourceTranscript> {
            let result = self.0;
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                result
                    .map(|text| SourceTranscript {
                        provider: Provider::Narilabs,
                        text: text.to_owned(),
                    })
                    .map_err(|failure| {
                        BoundaryError::new(BoundaryKind::Provider, "fake Nari Labs failure")
                            .with_public_message(failure.runtime_message())
                    })
            })
        }
    }

    fn instant_streams(nari: FakeNari) -> ProviderStreams {
        ProviderStreams {
            deepgram: Box::new(UnusedDeepgram),
            groq: Box::new(nari),
        }
    }

    #[tokio::test]
    async fn instant_takes_nari_alone() {
        let coordinator = ProviderCoordinator::start(
            PROVIDER_DEADLINE,
            ABORT_DEADLINE,
            instant_streams(FakeNari(Ok("send the report to Priya"))),
        );
        let completed = coordinator
            .complete_with_timings(CapturedAudio::new(vec![0; 3200]))
            .await
            .unwrap();
        // The unused slot is accounted for, never a Source Transcript.
        assert_eq!(completed.sources.len(), 1);
        assert_eq!(completed.sources[0].text, "send the report to Priya");
    }

    #[tokio::test]
    async fn each_nari_failure_survives_the_coordinator_as_its_category() {
        for failure in NarilabsFailure::ALL {
            let coordinator = ProviderCoordinator::start(
                PROVIDER_DEADLINE,
                ABORT_DEADLINE,
                instant_streams(FakeNari(Err(failure))),
            );
            let error = coordinator
                .complete_with_timings(CapturedAudio::new(vec![0; 3200]))
                .await
                .expect_err("no source");
            assert_eq!(error.public_message(), failure.runtime_message());
            assert_eq!(instant_failure_of(&error), Some(failure), "{failure:?}");
        }
    }

    #[test]
    fn only_provider_failures_are_nari_failures_and_uncategorized_ones_are_unreachable() {
        let deadline = BoundaryError::new(
            BoundaryKind::Provider,
            format!("{UNUSED_DEEPGRAM}; Provider Deadline elapsed"),
        );
        assert_eq!(
            instant_failure_of(&deadline),
            Some(NarilabsFailure::Unreachable)
        );
        let refused = NarilabsFailure::Rejected.runtime_message();
        for kind in [
            BoundaryKind::Capture,
            BoundaryKind::SilentRecording,
            BoundaryKind::Delivery,
            BoundaryKind::SecretStorage,
        ] {
            let error = BoundaryError::new(kind, "not Nari Labs").with_public_message(refused);
            assert_eq!(instant_failure_of(&error), None, "{kind:?}");
        }
    }

    #[test]
    fn a_recording_keeps_its_start_until_it_ends() {
        let start = Instant::now();
        let later = start + Duration::from_secs(5);
        let recording = next_phase(None, Phase::Recording, start);
        let hands_free = next_phase(recording, Phase::HandsFree, later);
        assert_eq!(hands_free, Some((Phase::HandsFree, start)));
        let processing = next_phase(hands_free, Phase::Processing, later);
        assert_eq!(processing, Some((Phase::Processing, start)));
        for end in [Phase::Idle, Phase::Done, Phase::Copied, Phase::Error] {
            assert_eq!(next_phase(processing, end, later), None);
        }
        // The next Recording starts its own clock.
        assert_eq!(
            next_phase(processing, Phase::Recording, later),
            Some((Phase::Recording, later))
        );
    }

    #[test]
    fn a_single_taps_audio_never_leaves_the_gate() {
        let mut gate = AudioGate::new(false);
        for byte in 1..=4u8 {
            gate.push(AudioChunk(vec![byte; 640]));
            assert!(gate.next_to_send().is_none(), "chunk {byte} held");
        }
        // The tap is cancelled here: the gate is dropped with all of it.
    }

    #[test]
    fn a_confirmed_press_sends_its_held_audio_first_then_streams() {
        let mut gate = AudioGate::new(false);
        gate.push(AudioChunk(vec![1, 1]));
        gate.push(AudioChunk(vec![2, 2]));
        gate.confirm();
        gate.push(AudioChunk(vec![3, 3]));
        let sent: Vec<_> = std::iter::from_fn(|| gate.next_to_send())
            .map(|chunk| chunk.0)
            .collect();
        assert_eq!(sent, [vec![1, 1], vec![2, 2], vec![3, 3]]);
        gate.push(AudioChunk(vec![4, 4]));
        assert_eq!(gate.next_to_send().map(|chunk| chunk.0), Some(vec![4, 4]));

        // A press confirmed during startup (held, or a double tap) streams
        // straight through.
        let mut gate = AudioGate::new(true);
        gate.push(AudioChunk(vec![5, 5]));
        assert_eq!(gate.next_to_send().map(|chunk| chunk.0), Some(vec![5, 5]));
    }

    #[tokio::test]
    async fn a_hold_confirmed_during_startup_is_remembered() {
        let (send, mut actions) = mpsc::unbounded_channel();
        let ended: EndedSink = Arc::new(|_| {});
        let mut trigger = StartupTrigger::new(1, &mut actions, &ended);
        send.send(Action::Held(1)).unwrap();
        send.send(Action::Held(2)).unwrap();
        send.send(Action::Stop(1)).unwrap();
        assert!(matches!(trigger.next().await, TriggerAction::Stop));
        assert!(trigger.confirmed());

        let mut trigger = StartupTrigger::new(2, &mut actions, &ended);
        send.send(Action::Cancel(2)).unwrap();
        assert!(matches!(trigger.next().await, TriggerAction::Cancel));
        assert!(!trigger.confirmed(), "a tap is never confirmed");
    }

    #[tokio::test]
    async fn listening_is_reported_only_after_audio_arrives_even_if_providers_start_first() {
        let (_send, mut actions) = mpsc::unbounded_channel();
        let ended: EndedSink = Arc::new(|_| {});
        let mut trigger = StartupTrigger::new(1, &mut actions, &ended);
        let (first_audio, audio) = tokio::sync::oneshot::channel();
        let events = std::cell::RefCell::new(Vec::new());
        let start = start_recording(
            async {
                audio.await.unwrap();
                Ok(startup_mic(None))
            },
            async {
                events.borrow_mut().push("providers started");
                Ok("providers")
            },
            std::future::pending(),
            |phase| {
                assert_eq!(phase, Phase::Recording);
                events.borrow_mut().push("recording");
            },
            &mut trigger,
        );
        tokio::pin!(start);
        poll_fn(|cx| {
            assert!(start.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(*events.borrow(), ["providers started"]);

        first_audio.send(()).unwrap();
        assert!(matches!(
            start.await.unwrap(),
            Some((RecordingAudio::Live(_), "providers"))
        ));
        assert_eq!(*events.borrow(), ["providers started", "recording"]);
    }

    #[tokio::test]
    async fn a_cold_open_shows_starting_until_the_first_audio() {
        let (_send, mut actions) = mpsc::unbounded_channel();
        let ended: EndedSink = Arc::new(|_| {});
        let mut trigger = StartupTrigger::new(1, &mut actions, &ended);
        let (first_audio, audio) = tokio::sync::oneshot::channel();
        let phases = std::cell::RefCell::new(Vec::new());
        let start = start_recording(
            async {
                audio.await.unwrap();
                Ok(startup_mic(None))
            },
            async { Ok(()) },
            async {},
            |phase| phases.borrow_mut().push(phase),
            &mut trigger,
        );
        tokio::pin!(start);
        poll_fn(|cx| {
            assert!(start.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(*phases.borrow(), [Phase::Starting]);

        first_audio.send(()).unwrap();
        assert!(start.await.unwrap().is_some());
        assert_eq!(*phases.borrow(), [Phase::Starting, Phase::Recording]);
    }

    #[tokio::test]
    async fn a_ready_stream_skips_starting() {
        let (_send, mut actions) = mpsc::unbounded_channel();
        let ended: EndedSink = Arc::new(|_| {});
        let mut trigger = StartupTrigger::new(1, &mut actions, &ended);
        let phases = std::cell::RefCell::new(Vec::new());
        // The cold signal never fires when the ready stream takes the press.
        let start = start_recording(
            async { Ok(startup_mic(None)) },
            async { Ok(()) },
            std::future::pending(),
            |phase| phases.borrow_mut().push(phase),
            &mut trigger,
        );
        assert!(start.await.unwrap().is_some());
        assert_eq!(*phases.borrow(), [Phase::Recording]);
    }

    #[tokio::test]
    async fn listening_does_not_wait_for_provider_setup() {
        let (_send, mut actions) = mpsc::unbounded_channel();
        let ended: EndedSink = Arc::new(|_| {});
        let mut trigger = StartupTrigger::new(1, &mut actions, &ended);
        let (providers_ready, providers) = tokio::sync::oneshot::channel();
        let listening = std::cell::Cell::new(false);
        let start = start_recording(
            async { Ok(startup_mic(None)) },
            async { Ok(providers.await.unwrap()) },
            std::future::pending(),
            |phase| {
                assert_eq!(phase, Phase::Recording);
                listening.set(true);
            },
            &mut trigger,
        );
        tokio::pin!(start);
        poll_fn(|cx| {
            assert!(start.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert!(listening.get());

        providers_ready.send("providers").unwrap();
        assert!(matches!(
            start.await.unwrap(),
            Some((RecordingAudio::Live(_), "providers"))
        ));
    }

    #[tokio::test]
    async fn stop_or_cancel_during_startup_ends_quietly() {
        for action in [Action::Stop(1), Action::Cancel(1)] {
            let (send, mut actions) = mpsc::unbounded_channel();
            let ended: EndedSink = Arc::new(|_| {});
            let mut trigger = StartupTrigger::new(1, &mut actions, &ended);
            let (callback, audio) = tokio::sync::oneshot::channel();
            let start = start_recording(
                async {
                    audio.await.unwrap();
                    Ok(startup_mic(None))
                },
                std::future::pending::<Result<(), BoundaryError>>(),
                std::future::pending(),
                |_| panic!("bars shown for {action:?}"),
                &mut trigger,
            );
            let mut start = Box::pin(start);
            poll_fn(|cx| {
                assert!(start.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            send.send(action).unwrap();
            // Both the action and audio can be ready before the next poll.
            callback.send(()).unwrap();
            poll_fn(|cx| {
                assert!(matches!(start.as_mut().poll(cx), Poll::Ready(Ok(None))));
                Poll::Ready(())
            })
            .await;
        }
    }

    #[tokio::test]
    async fn stop_after_first_audio_finishes_the_mic_before_providers_are_ready() {
        let (send, mut actions) = mpsc::unbounded_channel();
        let ended: EndedSink = Arc::new(|_| {});
        let mut trigger = StartupTrigger::new(1, &mut actions, &ended);
        let (providers_ready, providers) = tokio::sync::oneshot::channel();
        let (finished, mut stopped) = tokio::sync::oneshot::channel();
        let phases = std::cell::RefCell::new(Vec::new());
        let start = start_recording(
            async { Ok(startup_mic(Some(finished))) },
            async {
                providers.await.unwrap();
                Ok(())
            },
            std::future::pending(),
            |phase| phases.borrow_mut().push(phase),
            &mut trigger,
        );
        tokio::pin!(start);
        poll_fn(|cx| {
            assert!(start.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        send.send(Action::Stop(1)).unwrap();
        poll_fn(|cx| {
            assert!(start.as_mut().poll(cx).is_pending());
            assert_eq!(stopped.try_recv(), Ok(()));
            assert_eq!(*phases.borrow(), [Phase::Recording, Phase::Processing]);
            Poll::Ready(())
        })
        .await;
        providers_ready.send(()).unwrap();
        let Some((RecordingAudio::Stopped(audio), ())) = start.await.unwrap() else {
            panic!("expected buffered audio from the stopped mic");
        };
        assert_eq!(audio.pcm_s16le_mono_16khz(), [1, 2]);
    }

    fn startup_mic(finished: Option<tokio::sync::oneshot::Sender<()>>) -> Box<dyn ActiveCapture> {
        struct StartupMic(Option<tokio::sync::oneshot::Sender<()>>);

        impl ActiveCapture for StartupMic {
            fn deadline_clock(&self) -> voisu_core::DeadlineClock {
                unreachable!("the capture pump has not started")
            }

            fn next_chunk(&mut self) -> BoundaryFuture<'_, Option<voisu_core::AudioChunk>> {
                unreachable!("the capture pump has not started")
            }

            fn finish(&mut self) -> BoundaryFuture<'_, CapturedAudio> {
                Box::pin(async move {
                    self.0.take().unwrap().send(()).unwrap();
                    Ok(CapturedAudio::new(vec![1, 2]))
                })
            }

            fn abort(self: Box<Self>) -> BoundaryFuture<'static, ()> {
                unreachable!("startup drops the capture guard")
            }
        }

        Box::new(StartupMic(finished))
    }

    fn both_providers_heard(text: &str) -> Vec<SourceTranscript> {
        [Provider::Groq, Provider::Deepgram]
            .into_iter()
            .map(|provider| SourceTranscript {
                provider,
                text: text.to_owned(),
            })
            .collect()
    }

    #[test]
    fn spoken_new_line_and_new_paragraph_become_real_breaks() {
        let spoken = "first thought new line second thought";
        assert_eq!(
            format_locally(spoken.to_owned(), &both_providers_heard(spoken), &[]),
            "First thought.\nSecond thought"
        );
        let spoken = "hello new paragraph world";
        assert_eq!(
            format_locally(spoken.to_owned(), &both_providers_heard(spoken), &[]),
            "Hello.\n\nWorld."
        );
    }

    #[tokio::test]
    async fn a_chord_pressed_while_busy_is_refused_not_replayed() {
        let (tx, mut actions) = mpsc::unbounded_channel();
        let refused = Arc::new(Mutex::new(Vec::new()));
        let ended: EndedSink = {
            let refused = Arc::clone(&refused);
            Arc::new(move |id| refused.lock().unwrap().push(id))
        };
        for action in [
            Action::Start {
                id: 2,
                hotkey_at: Instant::now(),
            },
            Action::HandsFree(2),
            Action::Stop(2),
        ] {
            tx.send(action).unwrap();
        }
        // Busy for four polls: long enough to see every queued action.
        let mut polls = 0;
        let work = poll_fn(|cx| {
            polls += 1;
            if polls > 3 {
                Poll::Ready("transcript")
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        });
        assert_eq!(while_busy(work, &mut actions, &ended).await, "transcript");
        assert_eq!(*refused.lock().unwrap(), [2]);
        assert!(actions.try_recv().is_err(), "nothing left to replay");
    }
}
