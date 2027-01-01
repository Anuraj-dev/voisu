#![allow(clippy::too_many_arguments)]

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::{Either, select};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use voisu_app::asr_mode;
use voisu_app::asr_mode_queue::AsrModeQueue;
use voisu_app::audio_level::{LevelRegistry, LevelRing};
use voisu_app::cloud_ownership;
use voisu_app::config::{DeliveryMode, RenderingPolicy, Tone, WritingMode};
use voisu_app::daemon_lock::SingleInstance;
use voisu_app::dpr_cloud::DprCloudClient;
use voisu_app::dpr_pipeline::{
    DprCloudCapability, DprPipelineClockOrigin, DprTransformInput, SystemDprPipelineClock,
    dpr_pipeline_clock_origin, dpr_protected_tokens, dpr_source_context, dpr_transform_and_deliver,
};
use voisu_app::local_recovery;
use voisu_app::local_routing;
use voisu_app::local_routing::LocalStopResult;

use voisu_app::journal::{escape_journal_control, recording_journal_lines};
use voisu_app::minimal_grammar::MinimalGrammarAdapter;
use voisu_app::smart_writing::{
    CredentialGateEvidence, FinalTransformInput, GrammarGateCapability, ResolvedRecordingLanguages,
    final_transform_and_deliver,
};
use voisu_app::system::{
    CAPTURE_FINALIZE_DEADLINE, COPY_MODE_REASON, CredentialPreparationOwner,
    DIAGNOSTIC_RESPONSE_DEADLINE, DeepgramProvider, FedoraShortcutPortal, GrammarCapability,
    GroqProvider, INTENT_RECONSTRUCTION_DEADLINE, MergeResultValidator,
    PROCESSING_RESPONSE_DEADLINE, PROVIDER_COMPLETION_DEADLINE, PipeWireCapture,
    PortalClipboardDelivery, ProviderReaper, RECONCILIATION_DEADLINE, RECOVERY_ABORT_DEADLINE,
    WlClipboard, clipboard_backend_display_reachable,
};
use voisu_core::{
    ActiveCapture, AsrMode, AudioCapture, AudioChunk, BoundaryError, BoundaryFuture, BoundaryKind,
    CancelRegistry, CaptureLimit, CapturedAudio, Command, DaemonReadiness, DaemonState,
    DeadlineClock, DeliveryAdapter, DeliveryMethod, DeliveryOutcome, DiagnosticPage,
    DiagnosticRecord, DiagnosticStore, DprDiagnostic, EnglishEligibilityOutcome, FilePieceOutcome,
    IntentReconstructionDiagnostic, LifecycleEvidence, LifecycleStage, MAX_FILE_PIECE_BYTES,
    MergeResult, OverlayEvent, OverlayOutcome, PROTOCOL_VERSION, PasteActionState, PasteBackend,
    PreparedTranscriptDecision, Provider, ProviderCompletion, ProviderCoordinator, ProviderFailure,
    ProviderFailureStage, ProviderStream, ProviderStreams, ProviderWordConfidences,
    ReconciliationKind, ReconciliationModel, ReplayFixturePath, ReplayOutcome, Request, Response,
    RetentionPolicy, ShortcutPortal, SmartWritingDiagnostic, SourceTranscript,
    SourceTranscriptRecord, Transcript, TranscriptDecision, TranscriptDecisionPipeline,
    TranscriptProvider, TranscriptValidator, TriggerKeyBinding, VersionEnvelope,
    clamp_stored_transcript_text, replay_capture, resolve_session, sanitize_source_transcripts,
    socket_path, stop_anchored_timings,
};

const MAX_FRAME_BYTES: u64 = 16 * 1024;
const DIAGNOSTIC_PAGE_BYTES: usize = 64 * 1024;
/// The response-frame ceiling enforced by the shipped pre-paging CLI.
///
/// Requests without `paged: true` come from that compatibility path, so their
/// inline history must fit this cap including its newline frame delimiter.
const LEGACY_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const IO_DEADLINE: Duration = CAPTURE_FINALIZE_DEADLINE;
const MAX_CONNECTIONS: usize = 32;
const PROVIDER_DEADLINE: Duration = PROVIDER_COMPLETION_DEADLINE;
/// The canonical diagnostic recorded for the Deepgram Provider when it is
/// disabled for a Recording. Surfaced in history so a single-Provider Recording
/// records *why* only one source ran, never a silent absence.
const DEEPGRAM_DISABLED_DIAGNOSTIC: &str = "Deepgram disabled for this Recording";
static CONTROLLED_DELIVERY_PANICKED: AtomicBool = AtomicBool::new(false);

/// A one- or two-line description of the daemon for `--help`. It is normally
/// launched by the systemd user service, not invoked directly, so the help is
/// intentionally brief.
const DAEMON_HELP: &str = "\
voisu-daemon — the Voisu dictation daemon (background service).
It is started by the systemd user service; users interact with `voisu` instead.

usage: voisu-daemon [--systemd|--version|-V|--help|-h]";

fn main() {
    // The released binary must answer the standard version/help probes with
    // exit 0 before doing any daemon work (binding the socket, etc.).
    match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [flag] if flag == "--version" || flag == "-V" => {
            println!("voisu-daemon {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{DAEMON_HELP}");
            return;
        }
        _ => {}
    }
    // Under systemd the unit carries no display start condition (a skip is never
    // retried), so wait for the session display here, before any
    // display-dependent setup: exit 75 to be respawned with the manager's
    // environment once it arrives, or 78 (not restarted) if it never does.
    let systemd_owned = matches!(
        std::env::args().skip(1).collect::<Vec<_>>().as_slice(),
        [argument] if argument == "--systemd"
    );
    if let Some(code) = voisu_app::system::startup_display_gate(systemd_owned) {
        std::process::exit(code);
    }
    voisu_app::system::install_crypto_provider();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    // Test-only seam (VOISU_TEST_* namespace, never set by the packaged unit):
    // shrinks the blocking-pool idle keep-alive so the acceptance test for the
    // PR_SET_PDEATHSIG parent-THREAD contract can observe a pool-thread reap
    // in milliseconds instead of Tokio's production ~10 s.
    if let Some(keep_alive) = std::env::var("VOISU_TEST_BLOCKING_KEEP_ALIVE_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
    {
        builder.thread_keep_alive(Duration::from_millis(keep_alive));
    }
    let runtime = builder.build().expect("Tokio runtime construction failed");
    runtime.block_on(async_main());
}

async fn async_main() {
    let systemd_owned = matches!(
        std::env::args().skip(1).collect::<Vec<_>>().as_slice(),
        [argument] if argument == "--systemd"
    );
    if let Err(message) = run().await {
        // The service manager checks IPC before starting, but a manual daemon
        // may win the race after that check. A systemd-launched duplicate exits
        // cleanly so Restart=on-failure cannot create a crash loop.
        if systemd_owned && message == "voisu-daemon is already running" {
            eprintln!("manual or existing daemon detected; systemd instance not started");
            return;
        }
        eprintln!("{message}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let path = socket_path()?;
    let parent = path
        .parent()
        .ok_or_else(|| "daemon socket has no parent directory".to_owned())?;
    voisu_app::daemon_lock::create_private_runtime_dirs(parent)?;
    // Declared before the socket guard so it drops LAST on shutdown: the single-
    // instance lock must outlive socket cleanup, otherwise a replacement daemon
    // could acquire the lock and be spuriously rejected by the still-present socket.
    let _lock = SingleInstance::acquire(&parent.join("daemon.lock"))?;
    prepare_socket_path(&path)?;
    let listener = UnixListener::bind(&path)
        .map_err(|error| format!("cannot bind daemon socket {}: {error}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("cannot secure daemon socket: {error}"))?;
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| format!("cannot inspect daemon socket: {error}"))?;
    let _socket = SocketCleanup {
        path: path.clone(),
        device: metadata.dev(),
        inode: metadata.ino(),
    };

    // Correlated local diagnostics live in the private DURABLE state directory
    // and never leave the local machine. A state/store failure disables
    // diagnostics rather than startup: delivery must never depend on an
    // observability precondition. We deliberately do NOT fall back to the
    // runtime directory because logind removes it at logout; serving history
    // from there would silently claim durability the store does not have.
    let retention = RetentionPolicy::from_env();
    let diagnostics = match asr_mode::ensure_private_state_dir().and_then(|state| {
        DiagnosticStore::open(state.join("diagnostics"), retention)
            .map(Arc::new)
            .map_err(|error| format!("cannot open diagnostics store: {error}"))
    }) {
        Ok(store) => match store.cleanup_expired() {
            Ok(()) => Some(store),
            Err(error) => {
                eprintln!("diagnostics disabled: cleanup failed: {error}");
                None
            }
        },
        Err(error) => {
            eprintln!("diagnostics disabled: {error}");
            None
        }
    };
    local_recovery::expire_at_startup();
    local_recovery::spawn_hourly_expiry();
    voisu_app::update_notice::spawn_daemon_check();

    // An over-long VOISU_RECORDING_DEADLINE_MS is clamped to the one bounded
    // maximum. Say so once here rather than at the clamp itself, which runs on
    // every Recording: an operator who configured a longer maximum must learn
    // the real limit from the journal, not from being stopped by it.
    if let Some(notice) = voisu_app::system::recording_deadline_override_notice(
        std::env::var("VOISU_RECORDING_DEADLINE_MS").ok(),
    ) {
        eprintln!("{notice}");
    }

    let delivery_mode = voisu_app::config::delivery_mode();
    let controlled =
        std::env::var_os("VOISU_TEST_MODE").as_deref() == Some(std::ffi::OsStr::new("controlled"));

    let (initial_delivery, initial_paste) = build_delivery_adapter(controlled, delivery_mode);
    let daemon_readiness = daemon_readiness_snapshot(delivery_mode, initial_paste);
    let (actor_tx, actor_rx) = mpsc::channel(64);
    let levels = LevelRegistry::default();
    // The actor-owned reaper supervises capture and provider-stream cleanup.
    // A clone stays here so shutdown, after the actor has joined, drains any
    // process reap still retained before the Tokio runtime is torn down.
    let reaper = ProviderReaper::new();
    let actor = tokio::spawn(actor_loop(
        actor_rx,
        actor_tx.clone(),
        diagnostics,
        reaper.clone(),
        delivery_mode,
        levels.clone(),
        daemon_readiness,
        initial_delivery,
    ));
    // The Global Shortcuts portal listener runs off the actor so a slow or
    // unavailable portal never blocks the IPC surface. Each Trigger Key
    // activation is fed to the actor as a Toggle, reusing the actor's
    // serialization so repeated or concurrent activations cannot overlap.
    // Disabling it (VOISU_DISABLE_SHORTCUTS) keeps the daemon usable in
    // sessions or tests that have no desktop portal.
    let portal_owns_trigger = voisu_app::setup_profile::trigger_integration(
        &voisu_app::setup_profile::live_setup_facts(),
    )
        == voisu_app::setup_profile::TriggerIntegration::GlobalShortcutsPortal;
    if portal_owns_trigger && std::env::var_os("VOISU_DISABLE_SHORTCUTS").is_none() {
        tokio::spawn(shortcut_listener(actor_tx.clone()));
    }
    let connections = std::sync::Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|error| format!("cannot listen for SIGTERM: {error}"))?;

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(connection) => connection,
                    Err(error) => {
                        eprintln!("transient CLI accept failure: {error}");
                        continue;
                    }
                };
                let permit = match connections.clone().try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        tokio::spawn(async move {
                            let payload = serde_json::to_vec(&Response::rejected(
                                None,
                                "daemon is busy; retry when Idle",
                            ))
                            .unwrap_or_default();
                            let mut stream = stream;
                            let _ = timeout(IO_DEADLINE, async {
                                use tokio::io::AsyncWriteExt;
                                stream.write_all(&payload).await?;
                                stream.write_all(b"\n").await?;
                                Ok::<_, std::io::Error>(())
                            })
                            .await;
                        });
                        continue;
                    }
                };
                let actor = actor_tx.clone();
                let levels = levels.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = serve(stream, actor, levels).await;
                });
            }
            signal = tokio::signal::ctrl_c() => {
                signal.map_err(|error| format!("cannot listen for shutdown: {error}"))?;
                return shutdown(actor, actor_tx, reaper).await;
            }
            _ = terminate.recv() => return shutdown(actor, actor_tx, reaper).await,
        }
    }
}

/// Gates runtime teardown on the actor finishing its work: any active Recording
/// is stopped and processed to completion, every in-flight workflow acknowledges
/// (each drains the provider reaper before acknowledging), and the actor task is
/// joined. Only after every stream Drop and adoption is therefore complete does
/// the final bounded drain run, so provider streams are never dropped by runtime
/// teardown and no retained curl reap outlives the runtime.
async fn shutdown(
    actor: JoinHandle<()>,
    actor_tx: mpsc::Sender<ActorMessage>,
    reaper: ProviderReaper,
) -> Result<(), String> {
    let (ack_tx, ack_rx) = oneshot::channel();
    if actor_tx.send(ActorMessage::Shutdown(ack_tx)).await.is_ok()
        && timeout(PROCESSING_RESPONSE_DEADLINE, ack_rx).await.is_err()
    {
        eprintln!("shutdown: actor did not acknowledge within the processing bound");
    }
    drop(actor_tx);
    // Join the actor WITHOUT racing it against a deadline: dropping this handle
    // on a timeout would detach the still-running actor while it owns provider
    // streams, and the final drain below could then observe an empty supervisor
    // before those streams drop. Every wait inside the actor is itself bounded,
    // so this join terminates within the actor's internal budget; the unit's
    // explicit TimeoutStopSec is the external last-resort backstop.
    if actor.await.is_err() {
        eprintln!("shutdown: actor task panicked");
    }
    // All stream Drops and adoptions are complete now, so drain to completion:
    // a single bounded drain that timed out would retain the unfinished cleanup
    // only for this function to return and drop the runtime over it.
    reaper.drain_credential_lane().await;
    reaper.drain_to_completion(RECOVERY_ABORT_DEADLINE).await;
    Ok(())
}

fn prepare_socket_path(path: &Path) -> Result<(), String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot inspect daemon socket: {error}")),
    };
    if !metadata.file_type().is_socket() {
        return Err("refusing to replace unsafe daemon socket path".to_owned());
    }
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        return Err("voisu-daemon is already running".to_owned());
    }
    fs::remove_file(path).map_err(|error| format!("cannot remove stale daemon socket: {error}"))
}

struct SocketCleanup {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path)
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

// Completion payloads are boxed: each carries adapters plus evidence (hundreds
// of bytes), and an unboxed variant would bloat every ActorMessage on the
// channel to the largest completion's size.
enum ActorMessage {
    Command(Command, oneshot::Sender<Response>),
    Started(Box<StartupCompletion>),
    PumpTerminated(u64),
    AuthorizeDelivery {
        id: u64,
        correlation_id: String,
        reply: oneshot::Sender<bool>,
    },
    /// The Processing Recording's Delivery landed. The actor retains its
    /// Overlay event now, while diagnostics and the provider reaper drain are
    /// still running, so the Overlay can confirm the paste at once. The
    /// `Completed` that follows recognizes the event by correlation ID and
    /// does not retain a second one.
    DeliveryLanded {
        id: u64,
        correlation_id: String,
        method: DeliveryMethod,
        fallback_reason: Option<String>,
        truncated: bool,
    },
    Completed(Box<Completion>),
    Recovered(u64),
    ReplayCompleted(Box<ReplayCompletion>),
    /// The Global Shortcuts listener reports the desktop-approved Trigger Key
    /// binding once (or `None` when the portal is unavailable or denied), so the
    /// `Shortcut` command can display it. Binding never gates Recording control.
    ShortcutBound(Option<TriggerKeyBinding>),
    /// Off-actor ASR admission finished. Begin capture only if this token is
    /// still the pending start.
    CaptureAdmitted {
        token: u64,
        result: Result<AsrMode, Box<Response>>,
    },
    /// One piece of a file to transcribe. It runs beside the lifecycle state,
    /// never as part of it, so it cannot refuse a Recording.
    TranscribePiece {
        engine: AsrMode,
        pcm: Vec<u8>,
        reply: oneshot::Sender<Response>,
    },
    /// Graceful shutdown request from the signal handler. The actor stops any
    /// active Recording, waits for every in-flight workflow to acknowledge —
    /// each workflow drains the provider reaper before acknowledging — and only
    /// then replies and returns, so the runtime is never torn down over live
    /// capture, provider, or blocking cleanup work.
    Shutdown(oneshot::Sender<()>),
}

/// Ownership handed back once a fixture replay finishes: the provider and
/// validation adapters return to the actor's pool so the daemon is reusable, and
/// the client reply carries the replay outcome.
struct ReplayCompletion {
    id: u64,
    deepgram: Box<dyn TranscriptProvider>,
    groq: Box<dyn TranscriptProvider>,
    validator: Box<dyn TranscriptValidator>,
    reply: oneshot::Sender<Response>,
    response: Response,
}

struct StartupCompletion {
    id: u64,
    capture: Box<dyn AudioCapture>,
    deepgram: Box<dyn TranscriptProvider>,
    groq: Box<dyn TranscriptProvider>,
    result: Result<(Box<dyn ActiveCapture>, ProviderStreams), StartFailure>,
    level_ring: Arc<LevelRing>,
    writing_mode: WritingMode,
    rendering_policy: RenderingPolicy,
    tone: Tone,
    asr_mode: AsrMode,
    dictionary_terms: Vec<String>,
    languages: ResolvedRecordingLanguages,
    reply: oneshot::Sender<Response>,
}

/// A failed start sequence hands back everything it already started so the
/// actor can track the abort to completion before the daemon is reusable.
struct StartFailure {
    error: BoundaryError,
    capture: Option<Box<dyn ActiveCapture>>,
    provider_stream: Option<Box<dyn ProviderStream>>,
    /// The provider whose `start()` failed, if the failure was a provider (not a
    /// capture) start. Recorded as a NotStarted ProviderFailure so a provider
    /// that never began is visible in history rather than a bare generic error.
    failed_provider: Option<Provider>,
}

struct ActiveRecording {
    id: u64,
    stop_tx: oneshot::Sender<()>,
    pump: JoinHandle<PumpOutput>,
    chunk_counter: Arc<AtomicU32>,
    first_chunk_ms: Arc<AtomicU64>,
    level_ring: Arc<LevelRing>,
    started_at: Instant,
    /// The capture's OWN Deadline clock, read from the capture at start. Not
    /// `started_at`: that is stamped after the providers start, and provider
    /// start can block on the keyring for an unbounded time, which would make
    /// every warning late by exactly that stall. Reporting only.
    deadline_clock: DeadlineClock,
    writing_mode: WritingMode,
    rendering_policy: RenderingPolicy,
    tone: Tone,
    asr_mode: AsrMode,
    dictionary_terms: Vec<String>,
    languages: ResolvedRecordingLanguages,
    evidence: LifecycleEvidence,
}

/// Ownership handed back by the capture pump once a Recording stops: the still-
/// live capture and provider coordinator, plus any error hit while streaming
/// live chunks to the providers.
struct PumpOutput {
    capture: Box<dyn ActiveCapture>,
    providers: ProviderCoordinator,
    stream_error: Option<BoundaryError>,
    capture_limit: Option<CaptureLimit>,
}

enum PendingCapture {
    Start,
    Replay(ReplayFixturePath),
}

enum ActorState {
    Idle,
    /// Start/Replay admission is off the loop so Stop/Shutdown stay handleable.
    Admitting {
        token: u64,
        pending: PendingCapture,
        reply: oneshot::Sender<Response>,
    },
    Starting {
        id: u64,
        correlation_id: String,
        asr_mode: AsrMode,
    },
    Recording(ActiveRecording),
    Processing(LifecycleEvidence),
    /// A failed start's aborts are still in flight. Publicly the daemon reads
    /// idle and stays responsive, but Start/Toggle are rejected with a
    /// retryable message until the cleanup acknowledges completion: deferring
    /// commands instead would reorder them and could begin a Recording whose
    /// client already gave up (see docs/adr/).
    Recovering(u64),
    /// A fixture replay is borrowing the provider and validation adapters. The
    /// daemon reads idle but rejects Start/Toggle until the replay returns them.
    Replaying(u64),
}

struct Completion {
    id: u64,
    result: Result<(), BoundaryError>,
    evidence: LifecycleEvidence,
    validator: Box<dyn TranscriptValidator>,
    delivery: Box<dyn DeliveryAdapter>,
    reply: Option<oneshot::Sender<Response>>,
    publish_terminal_outcome: bool,
}

/// The adapters and Recording outcome returned through the processing task's
/// supervisor. If processing panics, the supervisor rebuilds the stateless
/// adapters and still sends a failed Completed acknowledgement.
struct RecordingResult {
    result: Result<(), BoundaryError>,
    evidence: LifecycleEvidence,
    validator: Box<dyn TranscriptValidator>,
    delivery: Box<dyn DeliveryAdapter>,
}

async fn actor_loop(
    mut rx: mpsc::Receiver<ActorMessage>,
    tx: mpsc::Sender<ActorMessage>,
    diagnostics: Option<Arc<DiagnosticStore>>,
    reaper: ProviderReaper,
    delivery_mode: DeliveryMode,
    levels: LevelRegistry,
    daemon_readiness: Option<DaemonReadiness>,
    initial_delivery: Box<dyn DeliveryAdapter>,
) {
    let mut state = ActorState::Idle;
    // Retained only for the observer-facing Status response. It never controls
    // the lifecycle and is replaced by the next Recording outcome. The instance
    // marker scopes event ids to this daemon process, so a restart (which resets
    // the id counter) can never reuse an id an observer already displayed.
    let daemon_instance = daemon_instance_id();
    let mut next_overlay_event_id = 1_u64;
    let mut last_overlay_event: Option<OverlayEvent> = None;
    let mut next_id = 1_u64;
    // Raw audio is retained only when the user explicitly enables debug capture.
    let debug_capture = std::env::var_os("VOISU_DEBUG_CAPTURE").is_some();
    let test_mode = std::env::var_os("VOISU_TEST_MODE");
    let controlled = test_mode.as_deref() == Some(std::ffi::OsStr::new("controlled"));
    let controlled_deadlines =
        controlled || test_mode.as_deref() == Some(std::ffi::OsStr::new("system-boundaries"));
    let dpr_enabled = voisu_app::config::dpr_enabled();
    let qwen_format_enabled = voisu_app::config::qwen_format_enabled();
    let mut grammar_adapter = None;
    let mut dpr_client = None;
    let mut capture: Option<Box<dyn AudioCapture>> = Some(if controlled {
        Box::new(ControlledCapture::from_env(levels.clone()))
    } else {
        Box::new(PipeWireCapture::new(reaper.clone(), levels.clone()))
    });
    // The persisted (or env-overridden) Deepgram toggle, resolved once at daemon
    // start. Default ON puts the daemon on the reconciled dual-Provider path;
    // when OFF (via `voisu deepgram off` or VOISU_DISABLE_DEEPGRAM) the Deepgram
    // adapter is a no-network stand-in so `begin_recording` never opens a Deepgram
    // stream and the completion barrier waits on Groq alone.
    let deepgram_enabled = voisu_app::config::deepgram_enabled();
    // Delivery mode was resolved once before the actor started. A running
    // daemon keeps that choice until its next restart.
    // Production adapters are built only at a Recording or replay boundary,
    // after resolving that operation's dictionary snapshot below. Controlled
    // adapters keep their existing one-shot failure seams across retries.
    // Controlled adapters are built once at daemon start with one language
    // resolution; every production Recording/replay boundary resolves its own
    // snapshot below. The controlled adapters themselves never send a request.
    let mut deepgram: Option<Box<dyn TranscriptProvider>> = None;
    let mut groq: Option<Box<dyn TranscriptProvider>> = None;
    // The processing supervisor cannot inspect task-local provider state after a
    // panic, so retain the providers configured for this Recording beside the
    // actor-owned adapters and pass that list into every supervised stop path.
    let configured_providers = vec![Provider::Deepgram, Provider::Groq];
    let intent_reconstruction = voisu_app::config::intent_reconstruction_enabled();
    let mut validator: Option<Box<dyn TranscriptValidator>> = if controlled {
        Some(Box::new(ControlledValidator::from_env(
            intent_reconstruction,
        )))
    } else if intent_reconstruction {
        Some(Box::new(MergeResultValidator::intent_reconstruction(
            reaper.clone(),
        )))
    } else {
        Some(Box::new(MergeResultValidator::new(reaper.clone())))
    };
    let mut delivery: Option<Box<dyn DeliveryAdapter>> = Some(initial_delivery);
    // The desktop-approved Trigger Key binding, once the portal listener reports
    // it. `None` means no Trigger Key is bound (portal unavailable or denied),
    // which never prevents CLI Recording control.
    let mut shortcut_binding: Option<TriggerKeyBinding> = None;
    // A pending graceful-shutdown acknowledgement. Once set, the actor keeps
    // processing messages until every in-flight workflow has acknowledged and
    // the state returns to Idle, then acknowledges and returns so `shutdown`
    // can join this task before the runtime is torn down.
    let mut shutdown_ack: Option<oneshot::Sender<()>> = None;
    let asr_queue = AsrModeQueue::spawn();
    let mut next_admission_token: u64 = 0;
    // One file piece at a time. The set owns its task so shutdown can cancel
    // it; its own reaper keeps its cleanup out of every Recording's drain.
    let file_slot = Arc::new(Semaphore::new(1));
    let mut file_pieces = tokio::task::JoinSet::new();
    let file_reaper = ProviderReaper::new();

    while let Some(message) = rx.recv().await {
        match message {
            ActorMessage::Command(command, reply) => match command {
                Command::Status => {
                    let response = status_response(&state, daemon_readiness.as_ref());
                    reply_with_asr_status(response, active_asr_mode(&state), reply);
                }
                Command::SetAsrMode(mode) => {
                    asr_queue.persist(mode, state_label(&state), active_asr_mode(&state), reply);
                }
                Command::OverlayStatus => {
                    let response = overlay_status_response(
                        &state,
                        last_overlay_event.as_ref(),
                        daemon_readiness.as_ref(),
                    );
                    reply_with_asr_status(response, active_asr_mode(&state), reply);
                }
                Command::Level { after_seq } => {
                    let _ = reply.send(Response::with_level_frames(levels.after(after_seq)));
                }
                Command::Shortcut => {
                    let message = match &shortcut_binding {
                        Some(binding) => format!("Trigger Key: {}", binding.description),
                        None => "No Trigger Key is bound; start, stop, and toggle \
                                 remain available"
                            .to_owned(),
                    };
                    let _ = reply.send(Response::success(state_label(&state), message));
                }
                Command::History => {
                    let response = match diagnostics.as_ref() {
                        // Degraded mode: the daemon KNOWS there is no durable
                        // store this session and has already said so in the
                        // journal. Its established empty-history presentation
                        // stays, so a client that never had diagnostics is not
                        // newly broken.
                        None => Response::with_history(Vec::new()),
                        Some(store) => match store.history() {
                            Ok(records) => Response::with_history(records),
                            // A store that WAS readable at startup and is not
                            // now: the retained history is unknown, not empty.
                            // Reporting `[]` would present unknown data as
                            // durable truth, so this is an explicit failure.
                            // The bounded message matches `export`'s; the
                            // unbounded io detail goes to the journal only.
                            Err(error) => {
                                eprintln!(
                                    "diagnostics history read failed: {}",
                                    escape_journal_control(&error.to_string())
                                );
                                Response::rejected(
                                    Some(state_label(&state)),
                                    "Recording history is unavailable",
                                )
                            }
                        },
                    };
                    let _ = reply.send(response);
                }
                Command::Export(correlation_id) => {
                    let response = match diagnostics.as_ref() {
                        Some(store) => match store.find(correlation_id.as_str()) {
                            Ok(Some(record)) => Response::with_export(voisu_core::export_record(
                                record,
                                std::env::vars(),
                            )),
                            Ok(None) => Response::rejected(
                                Some(state_label(&state)),
                                "no Recording with that id; find ids with voisu history --json",
                            ),
                            Err(_) => Response::rejected(
                                Some(state_label(&state)),
                                "Recording history is unavailable",
                            ),
                        },
                        None => Response::rejected(
                            Some(state_label(&state)),
                            "Recording history is unavailable",
                        ),
                    };
                    let _ = reply.send(response);
                }
                Command::Replay(_) if diagnostics.is_none() => {
                    let _ = reply.send(Response::rejected(
                        Some(state_label(&state)),
                        "Recording history is unavailable",
                    ));
                }
                Command::Replay(fixture_name) if matches!(state, ActorState::Idle) => {
                    let token = next_admission_token;
                    next_admission_token = next_admission_token.saturating_add(1);
                    enqueue_capture_admission(
                        &asr_queue,
                        tx.clone(),
                        token,
                        asr_mode::CaptureKind::Replay,
                        state_label(&state),
                        active_asr_mode(&state),
                    );
                    state = ActorState::Admitting {
                        token,
                        pending: PendingCapture::Replay(fixture_name),
                        reply,
                    };
                }
                Command::Replay(_) => {
                    let _ = reply.send(Response::rejected(
                        Some(state_label(&state)),
                        "cannot replay a fixture while a Recording is active",
                    ));
                }
                Command::TranscribePiece { .. } => {
                    // `serve` reads the audio and sends ActorMessage instead.
                    let _ = reply.send(Response::rejected(
                        Some(state_label(&state)),
                        "this command needs its audio",
                    ));
                }
                Command::Start | Command::Toggle
                    if matches!(state, ActorState::Recovering(_) | ActorState::Replaying(_)) =>
                {
                    // Immediate retryable rejection: replaying deferred
                    // commands would reorder Start/Stop and could begin a
                    // Recording after its client timed out.
                    let _ = reply.send(Response::rejected(
                        Some(DaemonState::Idle),
                        "Recording recovery in progress; retry shortly",
                    ));
                }
                Command::Start | Command::Toggle if matches!(state, ActorState::Idle) => {
                    let token = next_admission_token;
                    next_admission_token = next_admission_token.saturating_add(1);
                    enqueue_capture_admission(
                        &asr_queue,
                        tx.clone(),
                        token,
                        asr_mode::CaptureKind::Start,
                        state_label(&state),
                        active_asr_mode(&state),
                    );
                    state = ActorState::Admitting {
                        token,
                        pending: PendingCapture::Start,
                        reply,
                    };
                }
                Command::Start => {
                    let _ = reply.send(Response::rejected(
                        Some(state_label(&state)),
                        "Recording already active",
                    ));
                }
                Command::Stop | Command::Toggle
                    if matches!(state, ActorState::Admitting { .. }) =>
                {
                    cancel_pending_admission(&mut state, "Recording cancelled");
                    let _ = reply.send(Response::rejected(
                        Some(DaemonState::Idle),
                        "No Recording active",
                    ));
                }
                Command::Stop | Command::Toggle if matches!(state, ActorState::Recording(_)) => {
                    match take_active_recording(&mut state) {
                        Ok(recording) => {
                            if let Err((response, Some(reply))) = spawn_recording_processing(
                                &mut state,
                                recording,
                                &mut validator,
                                &mut delivery,
                                diagnostics.clone(),
                                debug_capture,
                                controlled,
                                deepgram_enabled,
                                delivery_mode,
                                configured_providers.clone(),
                                Some(reply),
                                false,
                                tx.clone(),
                                reaper.clone(),
                                grammar_adapter.clone(),
                                dpr_enabled,
                                dpr_client.clone(),
                            ) {
                                let _ = reply.send(*response);
                            }
                        }
                        Err(response) => {
                            let _ = reply.send(*response);
                        }
                    }
                }
                Command::Stop => {
                    let _ = reply.send(Response::rejected(
                        Some(state_label(&state)),
                        if matches!(state, ActorState::Processing(_)) {
                            "Recording is being processed"
                        } else {
                            "No Recording active"
                        },
                    ));
                }
                Command::Toggle => {
                    let _ = reply.send(Response::rejected(
                        Some(state_label(&state)),
                        if matches!(state, ActorState::Processing(_)) {
                            "Recording is being processed"
                        } else {
                            "Recording is starting"
                        },
                    ));
                }
            },
            ActorMessage::CaptureAdmitted { token, result } => {
                // A Local admission reserved the worker. Every `continue` below
                // drops this claim and releases it; only a begun capture or a
                // spawned Local replay takes the reservation over.
                let unstarted =
                    local_routing::UnstartedAdmission::claim(matches!(result, Ok(AsrMode::Local)));
                let pending = match std::mem::replace(&mut state, ActorState::Idle) {
                    ActorState::Admitting {
                        token: current,
                        pending,
                        reply,
                    } if current == token => Some((pending, reply)),
                    other => {
                        state = other;
                        None
                    }
                };
                let Some((pending, reply)) = pending else {
                    continue;
                };
                let admitted_mode = match result {
                    Ok(mode) => mode,
                    Err(response) => {
                        let _ = reply.send(*response);
                        continue;
                    }
                };
                if shutdown_ack.is_some() {
                    let _ = reply.send(Response::rejected(
                        Some(DaemonState::Idle),
                        "daemon is shutting down",
                    ));
                    continue;
                }
                if admitted_mode == AsrMode::Cloud {
                    let owned = cloud_ownership::construct_for_cloud(
                        admitted_mode,
                        controlled,
                        dpr_enabled,
                        qwen_format_enabled,
                        None,
                    );
                    if grammar_adapter.is_none() {
                        grammar_adapter = owned.grammar;
                    }
                    if dpr_client.is_none() {
                        dpr_client = owned.dpr;
                    }
                } else {
                    grammar_adapter = None;
                    dpr_client = None;
                    local_routing::begin_local_session();
                }
                match pending {
                    PendingCapture::Replay(fixture_name) if admitted_mode == AsrMode::Local => {
                        let id = next_id;
                        next_id += 1;
                        state = ActorState::Replaying(id);
                        let replay_snapshot = voisu_app::dictionary::dictionary_snapshot();
                        let formatting = local_routing::LocalFormatting::new(
                            voisu_app::config::writing_mode(),
                            dpr_enabled.then(voisu_app::config::rendering_policy),
                        );
                        let fixture_dir = diagnostics
                            .as_ref()
                            .expect("diagnostics availability checked above")
                            .fixture_dir();
                        let current_validator = validator.take().expect("validator is available");
                        let fixture_name = fixture_name.into_inner();
                        // replay_local releases the reservation on every outcome.
                        unstarted.hand_off();
                        let replay = tokio::spawn(async move {
                            let (deepgram_slot, groq_slot) = local_routing::cloud_free_slots();
                            let response = local_routing::replay_local(
                                &voisu_core::correlation_id(id),
                                &fixture_name,
                                replay_snapshot.user_terms,
                                formatting,
                                |name| {
                                    read_fixture(&fixture_dir, name)
                                        .map_err(|error| error.diagnostic().to_owned())
                                },
                            );
                            ReplayResult {
                                deepgram: deepgram_slot,
                                groq: groq_slot,
                                validator: current_validator,
                                response,
                            }
                        });
                        tokio::spawn(supervise_replay(
                            replay,
                            id,
                            false,
                            false,
                            Arc::new(Vec::new()),
                            Arc::new(String::new()),
                            Arc::new(String::new()),
                            reply,
                            tx.clone(),
                            reaper.clone(),
                        ));
                    }
                    PendingCapture::Replay(fixture_name) => {
                        if let Some(message) = local_routing::refuse_cloud_recovery_replay(
                            fixture_name.clone().into_inner().as_str(),
                            admitted_mode,
                        ) {
                            let _ =
                                reply.send(Response::rejected(Some(DaemonState::Idle), message));
                            continue;
                        }
                        let id = next_id;
                        next_id += 1;
                        state = ActorState::Replaying(id);
                        // Resolve a single snapshot before adapters are built. The
                        // replay supervisor only receives these values; its tail is
                        // deliberately filesystem-free.
                        let replay_snapshot = voisu_app::dictionary::dictionary_snapshot();
                        let replay_terms = replay_snapshot.merged;
                        let replay_keyterms =
                            Arc::new(voisu_app::dictionary::deepgram_keyterms(&replay_terms));
                        let replay_whisper_prompt = Arc::new(
                            voisu_app::dictionary::whisper_prompt_for_terms(&replay_terms),
                        );
                        // One language resolution for the whole replay: both
                        // provider builders and the supervised rebuild tail receive
                        // exactly this snapshot.
                        let replay_language = Arc::new(voisu_app::config::transcription_language());
                        validator
                            .as_mut()
                            .expect("validator is available")
                            .set_user_vocabulary(replay_snapshot.user_terms);
                        validator
                            .as_mut()
                            .expect("validator is available")
                            .set_dictionary_terms(replay_terms);
                        if !controlled {
                            deepgram = Some(build_deepgram_provider(
                                deepgram_enabled,
                                false,
                                &replay_keyterms,
                                &replay_language,
                                &reaper,
                            ));
                            groq = Some(build_groq_provider(
                                false,
                                replay_whisper_prompt.as_ref().clone(),
                                replay_language.as_ref().clone(),
                                &reaper,
                            ));
                        } else if deepgram.is_none() || groq.is_none() {
                            deepgram = Some(build_deepgram_provider(
                                deepgram_enabled,
                                true,
                                &replay_keyterms,
                                &replay_language,
                                &reaper,
                            ));
                            groq = Some(build_groq_provider(
                                true,
                                replay_whisper_prompt.as_ref().clone(),
                                replay_language.as_ref().clone(),
                                &reaper,
                            ));
                        }
                        let current_deepgram =
                            deepgram.take().expect("Deepgram adapter is available");
                        let current_groq = groq.take().expect("Groq adapter is available");
                        let current_validator = validator.take().expect("validator is available");
                        let provider_deadline = if controlled_deadlines
                            && std::env::var_os("VOISU_TEST_PROVIDER_DEADLINE_MS").is_some()
                        {
                            env_millis("VOISU_TEST_PROVIDER_DEADLINE_MS")
                                .max(Duration::from_millis(1))
                        } else {
                            PROVIDER_DEADLINE
                        };
                        // The replay runs supervised: its JoinHandle is awaited by a
                        // wrapper that reports completion on EVERY path, including a
                        // panic — otherwise a panic would drop the borrowed adapters
                        // and wedge the daemon in Replaying forever.
                        let replay = tokio::spawn(replay_recording(
                            fixture_name.into_inner(),
                            id,
                            diagnostics
                                .as_ref()
                                .expect("diagnostics availability checked above")
                                .fixture_dir(),
                            current_deepgram,
                            current_groq,
                            current_validator,
                            provider_deadline,
                            deepgram_enabled,
                        ));
                        tokio::spawn(supervise_replay(
                            replay,
                            id,
                            controlled,
                            deepgram_enabled,
                            replay_keyterms,
                            replay_whisper_prompt,
                            replay_language,
                            reply,
                            tx.clone(),
                            reaper.clone(),
                        ));
                    }
                    PendingCapture::Start => {
                        if admitted_mode == AsrMode::Local
                            && let Err(error) =
                                local_routing::quota_before_local_capture(local_recovery::enabled())
                        {
                            let _ = reply
                                .send(Response::rejected(Some(DaemonState::Idle), error.message()));
                            continue;
                        }
                        let id = next_id;
                        next_id += 1;
                        // A dictionary edit becomes visible at this Recording
                        // boundary, never mid-utterance. Both providers and the
                        // validator receive derivatives of exactly this one snapshot.
                        let session_snapshot = voisu_app::dictionary::dictionary_snapshot();
                        let session_terms = session_snapshot.merged;
                        let smart_dictionary_terms = session_terms.clone();
                        let session_keyterms =
                            voisu_app::dictionary::deepgram_keyterms(&session_terms);
                        let session_whisper_prompt =
                            voisu_app::dictionary::whisper_prompt_for_terms(&session_terms);
                        let writing_mode = voisu_app::config::writing_mode();
                        let rendering_policy = voisu_app::config::rendering_policy();
                        let tone = voisu_app::config::tone();
                        // One language resolution per Recording boundary: the same
                        // value is declared for every active provider (so
                        // EnglishEligibility reads exactly what the requests send)
                        // and handed to both request builders.
                        let transcription_language = voisu_app::config::transcription_language();
                        let mut language_declarations =
                            vec![(Provider::Groq, transcription_language.clone())];
                        if deepgram_enabled {
                            language_declarations
                                .push((Provider::Deepgram, transcription_language.clone()));
                        }
                        let languages = ResolvedRecordingLanguages::new(language_declarations);
                        let user_terms = session_snapshot.user_terms.clone();
                        validator
                            .as_mut()
                            .expect("validator is available")
                            .set_user_vocabulary(session_snapshot.user_terms);
                        validator
                            .as_mut()
                            .expect("validator is available")
                            .set_dictionary_terms(session_terms);
                        if admitted_mode != AsrMode::Local && !controlled {
                            deepgram = Some(build_deepgram_provider(
                                deepgram_enabled,
                                false,
                                &session_keyterms,
                                &transcription_language,
                                &reaper,
                            ));
                            groq = Some(build_groq_provider(
                                false,
                                session_whisper_prompt,
                                transcription_language,
                                &reaper,
                            ));
                        } else if admitted_mode != AsrMode::Local
                            && (deepgram.is_none() || groq.is_none())
                        {
                            deepgram = Some(build_deepgram_provider(
                                deepgram_enabled,
                                true,
                                &session_keyterms,
                                &transcription_language,
                                &reaper,
                            ));
                            groq = Some(build_groq_provider(
                                true,
                                session_whisper_prompt,
                                transcription_language.clone(),
                                &reaper,
                            ));
                        }
                        // The correlation ID exists from the moment the Recording is
                        // accepted, so startup failures and recovery evidence are
                        // correlated even though no adapter has started yet.
                        let correlation_id = voisu_core::correlation_id(id);
                        unstarted.begin_live_with_terms(&correlation_id, user_terms);
                        state = ActorState::Starting {
                            id,
                            correlation_id,
                            asr_mode: admitted_mode,
                        };
                        if let Some(delivery) = delivery.as_mut()
                            && let Err(error) = delivery.recording_started().await
                        {
                            eprintln!(
                                "Recording {id}: Delivery start precondition failed closed: {}",
                                error.diagnostic()
                            );
                        }
                        let mut current_capture =
                            capture.take().expect("capture adapter is available");
                        let (mut current_deepgram, mut current_groq) =
                            if admitted_mode == AsrMode::Local {
                                local_routing::cloud_free_slots()
                            } else {
                                (
                                    deepgram.take().expect("Deepgram adapter is available"),
                                    groq.take().expect("Groq adapter is available"),
                                )
                            };
                        let actor = tx.clone();
                        let level_ring = levels.begin_recording();
                        tokio::task::spawn_blocking(move || {
                            let result = begin_recording(
                                &mut current_capture,
                                &mut current_deepgram,
                                &mut current_groq,
                                id,
                            );
                            let _ = actor.blocking_send(ActorMessage::Started(Box::new(
                                StartupCompletion {
                                    id,
                                    capture: current_capture,
                                    deepgram: current_deepgram,
                                    groq: current_groq,
                                    result,
                                    level_ring,
                                    writing_mode,
                                    rendering_policy,
                                    tone,
                                    asr_mode: admitted_mode,
                                    dictionary_terms: smart_dictionary_terms,
                                    languages,
                                    reply,
                                },
                            )));
                        });
                    }
                }
            }
            ActorMessage::Started(started) => {
                let StartupCompletion {
                    id,
                    capture: returned_capture,
                    deepgram: returned_deepgram,
                    groq: returned_groq,
                    result,
                    level_ring,
                    writing_mode,
                    rendering_policy,
                    tone,
                    asr_mode: started_asr_mode,
                    dictionary_terms,
                    languages,
                    reply,
                } = *started;
                capture = Some(returned_capture);
                if controlled && started_asr_mode != AsrMode::Local {
                    deepgram = Some(returned_deepgram);
                    groq = Some(returned_groq);
                } else {
                    // The next production Recording/replay builds fresh
                    // providers from its own dictionary snapshot.
                    drop(returned_deepgram);
                    drop(returned_groq);
                }
                let correlation = match &state {
                    ActorState::Starting {
                        id: starting_id,
                        correlation_id,
                        ..
                    } if *starting_id == id => Some(correlation_id.clone()),
                    _ => None,
                };
                if let Some(correlation) = correlation {
                    match result {
                        Ok((active_capture, streams)) if shutdown_ack.is_some() => {
                            if started_asr_mode == AsrMode::Local {
                                local_routing::abandon_live(&correlation);
                            }
                            level_ring.deactivate();
                            // Shutdown arrived while this Recording was starting:
                            // never start the pump. Abort everything the start
                            // sequence produced, off the loop, drain the reaper,
                            // and leave through Recovering -> Recovered -> Idle.
                            // Like any other Recording outcome, this one is
                            // correlated: its record persists locally and the
                            // rejection carries the correlated evidence back.
                            let mut record = DiagnosticRecord::new(correlation.clone(), id);
                            record.error = Some("daemon is shutting down".to_owned());
                            record.recovery_attempted = true;
                            // Both provider streams started here and are torn down
                            // without producing a Source Transcript: record each
                            // as Aborted so shutdown-during-start is never a
                            // silent absence.
                            account_for_missing_providers(
                                &record.source_transcripts,
                                &mut record.provider_failures,
                                "daemon shutting down; Recording aborted during startup",
                            );
                            if !deepgram_enabled {
                                normalize_disabled_deepgram(&mut record.provider_failures);
                            }
                            if let Some(store) = diagnostics.as_ref()
                                && let Err(error) = store.record(record)
                            {
                                eprintln!(
                                    "Recording {id} [{correlation}]: writing diagnostics failed: {error}"
                                );
                            }
                            let mut evidence = base_evidence(
                                id,
                                correlation,
                                vec![
                                    LifecycleStage::CaptureStarted,
                                    LifecycleStage::ProvidersStarted,
                                ],
                            );
                            evidence.recovery_attempted = true;
                            let journal = recording_journal_lines(
                                id,
                                &evidence,
                                Some("daemon is shutting down"),
                            );
                            eprintln!("{}", journal.human);
                            eprintln!("{}", journal.structured);
                            let _ = reply.send(Response::with_evidence(
                                false,
                                Some(DaemonState::Idle),
                                "daemon is shutting down",
                                Some(evidence),
                            ));
                            state = ActorState::Recovering(id);
                            let actor = tx.clone();
                            let shutdown_reaper = reaper.clone();
                            tokio::spawn(async move {
                                let ProviderStreams { deepgram, groq } = streams;
                                let (capture_result, deepgram_result, groq_result) = tokio::join!(
                                    timeout(RECOVERY_ABORT_DEADLINE, active_capture.abort()),
                                    timeout(RECOVERY_ABORT_DEADLINE, deepgram.abort()),
                                    timeout(RECOVERY_ABORT_DEADLINE, groq.abort()),
                                );
                                for (label, result) in [
                                    ("capture", capture_result),
                                    ("Deepgram", deepgram_result),
                                    ("Groq", groq_result),
                                ] {
                                    match result {
                                        Ok(Ok(())) => {}
                                        Ok(Err(error)) => eprintln!(
                                            "Recording {id}: shutdown {label} abort failed: {}",
                                            error.diagnostic()
                                        ),
                                        Err(_) => eprintln!(
                                            "Recording {id}: shutdown {label} abort timed out"
                                        ),
                                    }
                                }
                                shutdown_reaper
                                    .drain_to_completion(RECOVERY_ABORT_DEADLINE)
                                    .await;
                                let _ = actor.send(ActorMessage::Recovered(id)).await;
                            });
                        }
                        Ok((active_capture, streams)) => {
                            // Read the capture's own Deadline clock BEFORE the
                            // capture is handed to the pump. It was stamped in
                            // begin(), so it already accounts for whatever the
                            // provider start cost — including a stalled keyring.
                            let deadline_clock = active_capture.deadline_clock();
                            let evidence = base_evidence(
                                id,
                                correlation,
                                vec![
                                    LifecycleStage::CaptureStarted,
                                    LifecycleStage::ProvidersStarted,
                                ],
                            );
                            let (stop_tx, stop_rx) = oneshot::channel();
                            let chunk_counter = Arc::new(AtomicU32::new(0));
                            let first_chunk_ms = Arc::new(AtomicU64::new(u64::MAX));
                            let started_at = Instant::now();
                            let provider_deadline = if controlled_deadlines
                                && std::env::var_os("VOISU_TEST_PROVIDER_DEADLINE_MS").is_some()
                            {
                                env_millis("VOISU_TEST_PROVIDER_DEADLINE_MS")
                                    .max(Duration::from_millis(1))
                            } else {
                                PROVIDER_DEADLINE
                            };
                            let coordinator = ProviderCoordinator::start(
                                provider_deadline,
                                RECOVERY_ABORT_DEADLINE,
                                streams,
                            );
                            let pump = tokio::spawn(capture_pump(
                                id,
                                active_capture,
                                coordinator,
                                stop_rx,
                                Arc::clone(&chunk_counter),
                                Arc::clone(&first_chunk_ms),
                                started_at,
                                tx.clone(),
                            ));
                            if controlled
                                && std::env::var_os("VOISU_TEST_WAIT_FOR_FIRST_CHUNK_BEFORE_START")
                                    .is_some()
                            {
                                // Two exits, never one. The counter is the
                                // intended marker, but a pump that terminates
                                // chunkless (capture died, provider streaming
                                // failed, zero-chunk Recording Deadline) can
                                // never raise it, and a wait on the counter
                                // alone would yield-loop inside the actor
                                // forever — wedging every later command. The
                                // pump always finishes after queuing
                                // `PumpTerminated`, so its JoinHandle is the
                                // deterministic second exit; a yield budget
                                // would only trade a wedge for a flake.
                                while chunk_counter.load(Ordering::SeqCst) == 0 {
                                    if pump.is_finished() {
                                        // Re-read once: a chunk streamed just
                                        // before termination still counts, and
                                        // must not be reported as chunkless.
                                        if chunk_counter.load(Ordering::SeqCst) == 0 {
                                            eprintln!(
                                                "Recording {id}: \
                                                 VOISU_TEST_WAIT_FOR_FIRST_CHUNK_BEFORE_START: \
                                                 the capture pump ended before any chunk streamed"
                                            );
                                        }
                                        break;
                                    }
                                    tokio::task::yield_now().await;
                                }
                            }
                            state = ActorState::Recording(ActiveRecording {
                                id,
                                stop_tx,
                                pump,
                                chunk_counter,
                                first_chunk_ms,
                                level_ring,
                                started_at,
                                deadline_clock,
                                writing_mode,
                                rendering_policy,
                                tone,
                                asr_mode: started_asr_mode,
                                dictionary_terms,
                                languages,
                                evidence,
                            });
                            let _ = reply.send(Response::success(
                                DaemonState::Recording,
                                "Recording started",
                            ));
                        }
                        Err(failure) => {
                            if started_asr_mode == AsrMode::Local {
                                local_routing::abandon_live(&correlation);
                            }
                            level_ring.deactivate();
                            let recovering =
                                failure.capture.is_some() || failure.provider_stream.is_some();
                            let mut evidence = base_evidence(id, correlation.clone(), Vec::new());
                            evidence.recovery_attempted = recovering;
                            let journal = recording_journal_lines(
                                id,
                                &evidence,
                                Some(failure.error.diagnostic()),
                            );
                            eprintln!(
                                "Recording {id} [{correlation}]: {}",
                                escape_journal_control(failure.error.diagnostic())
                            );
                            eprintln!("{}", journal.structured);
                            // A startup failure is correlated and retained like
                            // any other Recording outcome: its record persists
                            // locally and the rejection carries the correlated
                            // evidence back to the client.
                            let mut record = DiagnosticRecord::new(correlation.clone(), id);
                            record.error = Some(failure.error.public_message().to_owned());
                            record.recovery_attempted = recovering;
                            // Every configured provider ends this record with an
                            // entry matching how far it actually reached — no
                            // bare error with a silent absence, even when
                            // capture itself failed before any provider began.
                            // The provider whose start() failed and any provider
                            // never reached are NotStarted; a provider whose
                            // stream DID start before the failure (e.g. Deepgram
                            // when Groq start fails) is torn down without a
                            // Source Transcript, so it is Aborted.
                            if let Some(provider) = failure.failed_provider {
                                record.provider_failures.push(ProviderFailure::new(
                                    provider,
                                    ProviderFailureStage::NotStarted,
                                    failure.error.diagnostic().to_owned(),
                                ));
                            }
                            let started_provider = failure
                                .provider_stream
                                .as_ref()
                                .map(|stream| stream.provider());
                            for provider in [Provider::Deepgram, Provider::Groq] {
                                if record
                                    .provider_failures
                                    .iter()
                                    .any(|failure| failure.provider == provider)
                                {
                                    continue;
                                }
                                let (stage, diagnostic) = if started_provider == Some(provider) {
                                    (
                                        ProviderFailureStage::Aborted,
                                        "provider stream started but the Recording was aborted during startup",
                                    )
                                } else {
                                    (
                                        ProviderFailureStage::NotStarted,
                                        "provider not reached; startup aborted before it began",
                                    )
                                };
                                record
                                    .provider_failures
                                    .push(ProviderFailure::new(provider, stage, diagnostic));
                            }
                            if !deepgram_enabled {
                                normalize_disabled_deepgram(&mut record.provider_failures);
                            }
                            if let Some(store) = diagnostics.as_ref()
                                && let Err(error) = store.record(record)
                            {
                                eprintln!(
                                    "Recording {id} [{correlation}]: writing diagnostics failed: {error}"
                                );
                            }
                            let response = Response::with_evidence(
                                false,
                                Some(DaemonState::Idle),
                                failure.error.public_message(),
                                Some(evidence),
                            );
                            retain_overlay_event(
                                &mut next_overlay_event_id,
                                &mut last_overlay_event,
                                daemon_instance,
                                overlay_outcome(&failure.error),
                                failure.error.public_message().to_owned(),
                                None,
                            );
                            let _ = reply.send(response);
                            if recovering {
                                // The daemon reads idle immediately but rejects
                                // new Recordings until the bounded aborts
                                // acknowledge completion (ActorMessage::Recovered).
                                state = ActorState::Recovering(id);
                                tokio::spawn(recover_failed_start(
                                    id,
                                    correlation,
                                    failure,
                                    tx.clone(),
                                    reaper.clone(),
                                ));
                            } else {
                                state = ActorState::Idle;
                            }
                        }
                    }
                }
            }
            ActorMessage::Recovered(id) => {
                // The recovery workflow drained the provider reaper before this
                // acknowledgement, so the Idle transition never blocks the loop.
                if matches!(&state, ActorState::Recovering(recovering) if *recovering == id) {
                    state = ActorState::Idle;
                }
            }
            ActorMessage::ShortcutBound(binding) => {
                shortcut_binding = binding;
            }
            ActorMessage::ReplayCompleted(completed) => {
                let ReplayCompletion {
                    id,
                    deepgram: returned_deepgram,
                    groq: returned_groq,
                    validator: returned_validator,
                    reply,
                    response,
                } = *completed;
                if controlled {
                    deepgram = Some(returned_deepgram);
                    groq = Some(returned_groq);
                } else {
                    // Replay's next production invocation resolves and builds
                    // its own snapshot; retaining these adapters would be stale.
                    drop(returned_deepgram);
                    drop(returned_groq);
                }
                validator = Some(returned_validator);
                // `supervise_replay` drained the provider reaper before this
                // acknowledgement, so the Idle transition never blocks the loop.
                if matches!(&state, ActorState::Replaying(replaying) if *replaying == id) {
                    state = ActorState::Idle;
                }
                let _ = reply.send(response);
            }
            ActorMessage::TranscribePiece { engine, pcm, reply } => {
                while file_pieces.try_join_next().is_some() {}
                let daemon_state = state_label(&state);
                // Dictation goes first: no piece starts while the user speaks
                // or waits for text.
                let slot = (matches!(state, ActorState::Idle) && shutdown_ack.is_none())
                    .then(|| file_slot.clone().try_acquire_owned().ok())
                    .flatten();
                let Some(slot) = slot else {
                    let _ = reply.send(file_piece_response(
                        daemon_state,
                        Ok(FilePieceOutcome::Busy),
                    ));
                    continue;
                };
                let id = next_id;
                next_id += 1;
                let (admitted_tx, admitted_rx) = oneshot::channel();
                let reaper = file_reaper.clone();
                // Prepared on the admission queue, so an Engine switch or a
                // Start queued later cannot interleave with taking the worker.
                asr_queue.admit(
                    asr_mode::CaptureKind::File,
                    daemon_state,
                    active_asr_mode(&state),
                    move |result| {
                        let _ = admitted_tx.send(admit_file_piece(
                            result,
                            engine,
                            controlled,
                            deepgram_enabled,
                            &reaper,
                        ));
                    },
                );
                let reaper = file_reaper.clone();
                file_pieces.spawn(async move {
                    let outcome = match admitted_rx.await {
                        Ok(Ok(work)) => {
                            transcribe_file_piece(work, id, pcm, deepgram_enabled, &reaper).await
                        }
                        Ok(Err(message)) => Err(message),
                        Err(_) => Err("Voisu is shutting down".to_owned()),
                    };
                    drop(slot);
                    let _ = reply.send(file_piece_response(daemon_state, outcome));
                });
            }
            ActorMessage::PumpTerminated(id) => {
                if matches!(&state, ActorState::Recording(recording) if recording.id == id)
                    && let Ok(recording) = take_active_recording(&mut state)
                {
                    let _ = spawn_recording_processing(
                        &mut state,
                        recording,
                        &mut validator,
                        &mut delivery,
                        diagnostics.clone(),
                        debug_capture,
                        controlled,
                        deepgram_enabled,
                        delivery_mode,
                        configured_providers.clone(),
                        None,
                        true,
                        tx.clone(),
                        reaper.clone(),
                        grammar_adapter.clone(),
                        dpr_enabled,
                        dpr_client.clone(),
                    );
                }
            }
            ActorMessage::AuthorizeDelivery {
                id,
                correlation_id,
                reply,
            } => {
                let authorized = matches!(
                    &state,
                    ActorState::Processing(evidence)
                        if evidence.recording_id == id && evidence.correlation_id == correlation_id
                );
                let _ = reply.send(authorized);
            }
            ActorMessage::DeliveryLanded {
                id,
                correlation_id,
                method,
                fallback_reason,
                truncated,
            } => {
                // Same check as AuthorizeDelivery: only the Recording still
                // Processing may publish, so a late message from a superseded
                // Recording cannot overwrite a newer outcome.
                if matches!(
                    &state,
                    ActorState::Processing(evidence)
                        if evidence.recording_id == id && evidence.correlation_id == correlation_id
                ) {
                    let (outcome, message) = delivered_overlay_event(
                        Some(method),
                        fallback_reason.as_deref(),
                        truncated,
                    );
                    retain_overlay_event(
                        &mut next_overlay_event_id,
                        &mut last_overlay_event,
                        daemon_instance,
                        outcome,
                        message,
                        Some(correlation_id),
                    );
                }
            }
            ActorMessage::Completed(completed) => {
                let truncated = completed.evidence.truncated_by.is_some();
                let delivery_method = completed.evidence.delivery_method;
                let fallback_reason = completed.evidence.delivery_fallback_reason.clone();
                let correlation_id = completed.evidence.correlation_id.clone();
                validator = Some(completed.validator);
                delivery = Some(completed.delivery);
                if matches!(&state, ActorState::Processing(evidence) if evidence.recording_id == completed.id)
                {
                    // `supervise_recording` drained the provider reaper before
                    // sending this acknowledgement, so any stream dropped
                    // mid-cleanup has already completed its retained curl reap;
                    // the acknowledgement alone permits this Idle transition and
                    // the actor loop never blocks on the drain.
                    state = ActorState::Idle;
                    let response = match completed.result {
                        Ok(()) => {
                            if delivery_method.is_some() {
                                voisu_app::star_prompt::spawn_after_delivery();
                            }
                            // The journal is the only diagnostic surface that
                            // outlives the retention ring, so the healthy path
                            // reports its per-stage timings there too — not just
                            // the failing one.
                            let journal =
                                recording_journal_lines(completed.id, &completed.evidence, None);
                            eprintln!("{}", journal.human);
                            eprintln!("{}", journal.structured);
                            let response = Response::with_evidence(
                                true,
                                Some(DaemonState::Idle),
                                delivered_message(
                                    delivery_method,
                                    fallback_reason.as_deref(),
                                    truncated,
                                ),
                                Some(completed.evidence),
                            );
                            // DeliveryLanded normally retained this
                            // Recording's event already; a second id would
                            // flash and announce the confirmation twice.
                            let announced = last_overlay_event.as_ref().is_some_and(|event| {
                                event.correlation_id.as_deref() == Some(correlation_id.as_str())
                            });
                            if !announced {
                                let (outcome, message) = delivered_overlay_event(
                                    delivery_method,
                                    fallback_reason.as_deref(),
                                    truncated,
                                );
                                retain_overlay_event(
                                    &mut next_overlay_event_id,
                                    &mut last_overlay_event,
                                    daemon_instance,
                                    outcome,
                                    message,
                                    Some(correlation_id),
                                );
                            }
                            response
                        }
                        Err(error) => {
                            // Preserve the historical diagnostic line verbatim,
                            // then emit timings separately so free text cannot
                            // split or displace the machine record.
                            let journal = recording_journal_lines(
                                completed.id,
                                &completed.evidence,
                                Some(error.diagnostic()),
                            );
                            eprintln!("{}", journal.human);
                            eprintln!("{}", journal.structured);
                            let response = Response::with_evidence(
                                false,
                                Some(DaemonState::Idle),
                                error.public_message(),
                                Some(completed.evidence),
                            );
                            retain_overlay_event(
                                &mut next_overlay_event_id,
                                &mut last_overlay_event,
                                daemon_instance,
                                overlay_outcome(&error),
                                error.public_message().to_owned(),
                                Some(correlation_id),
                            );
                            response
                        }
                    };
                    // A Recording that ended without a waiting client — the
                    // Recording Deadline or the bounded buffer stopped it — has
                    // nowhere to report its terminal outcome but the journal.
                    // The line is origin-neutral: the same self-termination
                    // happens to a `voisu start` a user never stopped, so it
                    // reuses the operator's `Recording {id}:` prefix rather than
                    // claiming a Trigger Key that may never have been pressed.
                    if completed.publish_terminal_outcome {
                        eprintln!("Recording {}: {}", completed.id, response.message);
                    }
                    // Publishing and replying are independent: a call site that
                    // asks for both must not silently drop the client's channel
                    // and leave it with a bare RecvError.
                    if let Some(reply) = completed.reply {
                        let _ = reply.send(response);
                    }
                }
            }
            ActorMessage::Shutdown(ack) => {
                shutdown_ack = Some(ack);
                if matches!(state, ActorState::Admitting { .. }) {
                    cancel_pending_admission(&mut state, "daemon is shutting down");
                }
                if matches!(state, ActorState::Recording(_)) {
                    // Stop the active Recording exactly like a Stop command with
                    // no client reply: processing runs to completion (Delivery
                    // included) and its acknowledgement returns the actor to
                    // Idle, which releases the shutdown acknowledgement below.
                    if let Ok(recording) = take_active_recording(&mut state) {
                        let _ = spawn_recording_processing(
                            &mut state,
                            recording,
                            &mut validator,
                            &mut delivery,
                            diagnostics.clone(),
                            debug_capture,
                            controlled,
                            deepgram_enabled,
                            delivery_mode,
                            configured_providers.clone(),
                            None,
                            false,
                            tx.clone(),
                            reaper.clone(),
                            grammar_adapter.clone(),
                            dpr_enabled,
                            dpr_client.clone(),
                        );
                    }
                }
            }
        }
        // Graceful shutdown leaves only from Idle: every in-flight workflow has
        // acknowledged (each drained the provider reaper first), so no stream
        // Drop or adoption can still be outstanding when the actor returns and
        // `shutdown` joins it ahead of runtime teardown.
        if shutdown_ack.is_some() && matches!(state, ActorState::Idle) {
            // A cancelled piece drops its provider streams into its reaper.
            file_pieces.shutdown().await;
            file_reaper
                .drain_to_completion(RECOVERY_ABORT_DEADLINE)
                .await;
            if let Some(ack) = shutdown_ack.take() {
                let _ = ack.send(());
            }
            return;
        }
    }
}

fn take_active_recording(state: &mut ActorState) -> Result<ActiveRecording, Box<Response>> {
    match std::mem::replace(state, ActorState::Idle) {
        ActorState::Recording(recording) => Ok(recording),
        current => {
            let daemon_state = state_label(&current);
            *state = current;
            Err(Box::new(Response::rejected(
                Some(daemon_state),
                "Recording is no longer active",
            )))
        }
    }
}

fn spawn_recording_processing(
    state: &mut ActorState,
    recording: ActiveRecording,
    validator: &mut Option<Box<dyn TranscriptValidator>>,
    delivery: &mut Option<Box<dyn DeliveryAdapter>>,
    diagnostics: Option<Arc<DiagnosticStore>>,
    debug_capture: bool,
    controlled: bool,
    deepgram_enabled: bool,
    delivery_mode: DeliveryMode,
    configured_providers: Vec<Provider>,
    reply: Option<oneshot::Sender<Response>>,
    publish_terminal_outcome: bool,
    actor: mpsc::Sender<ActorMessage>,
    reaper: ProviderReaper,
    grammar_adapter: Option<MinimalGrammarAdapter>,
    dpr_enabled: bool,
    dpr_client: Option<DprCloudClient>,
) -> Result<(), (Box<Response>, Option<oneshot::Sender<Response>>)> {
    let (current_validator, current_delivery) = match (validator.take(), delivery.take()) {
        (Some(validator), Some(delivery)) => (validator, delivery),
        (validator_adapter, delivery_adapter) => {
            *validator = validator_adapter;
            *delivery = delivery_adapter;
            *state = ActorState::Recording(recording);
            return Err((
                Box::new(Response::rejected(
                    Some(state_label(state)),
                    "Recording adapters are unavailable",
                )),
                reply,
            ));
        }
    };
    let mut processing_evidence = recording.evidence.clone();
    recording.level_ring.deactivate();
    processing_evidence.streamed_chunk_count = recording.chunk_counter.load(Ordering::SeqCst);
    processing_evidence.first_chunk_ms = atomic_millis(&recording.first_chunk_ms);
    let panic_evidence = processing_evidence.clone();
    *state = ActorState::Processing(processing_evidence);
    let processing = tokio::spawn(process_recording(
        recording,
        current_validator,
        current_delivery,
        diagnostics.clone(),
        debug_capture,
        deepgram_enabled,
        reaper.clone(),
        grammar_adapter,
        dpr_enabled,
        dpr_client,
        actor.clone(),
    ));
    tokio::spawn(supervise_recording(
        processing,
        controlled,
        deepgram_enabled,
        delivery_mode,
        configured_providers,
        panic_evidence,
        reply,
        publish_terminal_outcome,
        actor,
        diagnostics,
        reaper,
    ));
    Ok(())
}

fn reply_with_asr_status(
    mut response: Response,
    active: Option<AsrMode>,
    reply: oneshot::Sender<Response>,
) {
    // ConfigLock flocks; keep it off the daemon actor.
    tokio::task::spawn_blocking(move || {
        asr_mode::attach_status(&mut response, active);
        let _ = reply.send(response);
    });
}

fn enqueue_capture_admission(
    queue: &AsrModeQueue,
    actor: mpsc::Sender<ActorMessage>,
    token: u64,
    kind: asr_mode::CaptureKind,
    daemon_state: DaemonState,
    active: Option<AsrMode>,
) {
    queue.admit(kind, daemon_state, active, move |result| {
        let _ = actor.blocking_send(ActorMessage::CaptureAdmitted { token, result });
    });
}

fn cancel_pending_admission(state: &mut ActorState, message: &str) {
    match std::mem::replace(state, ActorState::Idle) {
        ActorState::Admitting { reply, .. } => {
            let _ = reply.send(Response::rejected(Some(DaemonState::Idle), message));
        }
        other => *state = other,
    }
}

fn state_label(state: &ActorState) -> DaemonState {
    match state {
        ActorState::Idle
        | ActorState::Admitting { .. }
        | ActorState::Recovering(_)
        | ActorState::Replaying(_) => DaemonState::Idle,
        ActorState::Starting { .. } => DaemonState::Recording,
        ActorState::Recording(_) => DaemonState::Recording,
        ActorState::Processing(_) => DaemonState::Processing,
    }
}

fn active_asr_mode(state: &ActorState) -> Option<AsrMode> {
    match state {
        ActorState::Starting { asr_mode, .. } => Some(*asr_mode),
        ActorState::Recording(recording) => Some(recording.asr_mode),
        ActorState::Idle
        | ActorState::Admitting { .. }
        | ActorState::Processing(_)
        | ActorState::Recovering(_)
        | ActorState::Replaying(_) => None,
    }
}

fn status_response(state: &ActorState, readiness: Option<&DaemonReadiness>) -> Response {
    status_response_with_feedback(state, readiness)
}

fn overlay_status_response(
    state: &ActorState,
    event: Option<&OverlayEvent>,
    readiness: Option<&DaemonReadiness>,
) -> Response {
    let mut response = status_response_with_feedback(state, readiness);
    response.overlay_event = event.cloned();
    response
}

fn status_response_with_feedback(
    state: &ActorState,
    readiness: Option<&DaemonReadiness>,
) -> Response {
    let daemon_state = state_label(state);
    let mut response = Response::with_evidence(
        true,
        Some(daemon_state),
        daemon_state.cli_label(),
        match state {
            ActorState::Recording(recording) => {
                let mut evidence = recording.evidence.clone();
                evidence.streamed_chunk_count = recording.chunk_counter.load(Ordering::SeqCst);
                evidence.first_chunk_ms = atomic_millis(&recording.first_chunk_ms);
                Some(evidence)
            }
            ActorState::Processing(evidence) => Some(evidence.clone()),
            ActorState::Idle
            | ActorState::Admitting { .. }
            | ActorState::Starting { .. }
            | ActorState::Recovering(_)
            | ActorState::Replaying(_) => None,
        },
    );
    response.readiness = readiness.cloned();
    // Presentation-only headroom for the Overlay's approaching-limit warnings.
    // Saturating, so a Recording already past its Deadline (the stop is in
    // flight) reports zero rather than wrapping.
    if let ActorState::Recording(recording) = state {
        response.recording_remaining_ms = Some(
            recording
                .deadline_clock
                .remaining(Instant::now())
                .as_millis()
                .min(u64::MAX as u128) as u64,
        );
    }
    response
}

/// Capture the daemon's session facts once, before the actor starts. A running
/// systemd service must report the environment it actually inherited, not the
/// interactive CLI's later environment after a compositor/session change.
fn daemon_readiness_snapshot(
    delivery_mode: DeliveryMode,
    paste: PasteReadiness,
) -> Option<DaemonReadiness> {
    let controlled =
        std::env::var_os("VOISU_TEST_MODE").as_deref() == Some(std::ffi::OsStr::new("controlled"));
    if controlled && std::env::var_os("VOISU_TEST_REPORT_DAEMON_READINESS").is_none() {
        return None;
    }

    let session_type = std::env::var("XDG_SESSION_TYPE").ok();
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let x11_display = std::env::var("DISPLAY").ok();
    let x_authority = std::env::var("XAUTHORITY").ok();
    let hyprland_instance_signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
    let session = resolve_session(
        wayland_display.as_deref(),
        x11_display.as_deref(),
        session_type.as_deref(),
    );
    let clipboard_session = match session_type.as_deref() {
        Some(value) if value.eq_ignore_ascii_case("wayland") => voisu_core::SessionKind::Wayland,
        Some(value) if value.eq_ignore_ascii_case("x11") => voisu_core::SessionKind::X11,
        _ => session.session,
    };
    let clipboard_tool = voisu_core::clipboard_candidates(clipboard_session)
        .iter()
        .copied()
        .find(|tool| executable_on_path(tool.write_command().0));
    let clipboard_backend = clipboard_tool.map(|tool| tool.write_command().0.to_owned());
    // A declared Wayland service must have its Wayland endpoint. Falling back
    // to an inherited X11 DISPLAY would make a stale systemd environment look
    // healthy after the compositor changed sessions.
    let display_ready = match session_type.as_deref() {
        Some(value) if value.eq_ignore_ascii_case("wayland") => present(wayland_display.as_deref()),
        Some(value) if value.eq_ignore_ascii_case("x11") => present(x11_display.as_deref()),
        _ => match session.session {
            voisu_core::SessionKind::Wayland => present(wayland_display.as_deref()),
            voisu_core::SessionKind::X11 => present(x11_display.as_deref()),
            voisu_core::SessionKind::Unknown => false,
        },
    };
    // Presence of a display env var and a clipboard binary is not usability.
    // Probe the matching read tool in this process; do not write.
    let clipboard_usable =
        display_ready && clipboard_tool.is_some_and(clipboard_backend_display_reachable);
    Some(DaemonReadiness {
        session_type,
        wayland_display,
        x11_display,
        x_authority,
        hyprland_instance_signature,
        delivery_mode: delivery_mode.as_str().to_owned(),
        paste_action: paste.action,
        paste_backend: paste.backend,
        paste_shortcut: paste.shortcut,
        clipboard_usable,
        clipboard_backend,
    })
}

fn present(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.trim().is_empty())
}

fn executable_on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .map(|directory| directory.join(program))
        .any(|candidate| {
            fs::metadata(candidate)
                .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

/// Retain a terminal outcome for the observer path only. Lifecycle-command
/// responses (start/stop) never carry the observer payload; the Overlay learns
/// terminal outcomes exclusively through `Command::OverlayStatus`.
fn retain_overlay_event(
    next_id: &mut u64,
    last: &mut Option<OverlayEvent>,
    instance: u64,
    outcome: OverlayOutcome,
    message: String,
    correlation_id: Option<String>,
) {
    *last = Some(OverlayEvent {
        id: *next_id,
        instance,
        outcome,
        message,
        correlation_id,
    });
    *next_id += 1;
}

/// What `voisu stop` says once the Transcript reached the user. Copy mode copies
/// on purpose, so only a real paste fallback explains why it could not paste.
fn delivered_message(
    method: Option<DeliveryMethod>,
    fallback_reason: Option<&str>,
    truncated: bool,
) -> String {
    let outcome = match (method, fallback_reason) {
        (Some(DeliveryMethod::ClipboardFallback), Some(COPY_MODE_REASON)) => {
            "Copied. Paste with Ctrl+V".to_owned()
        }
        (Some(DeliveryMethod::ClipboardFallback), Some(why)) => {
            format!("Couldn't paste; text is on your clipboard ({why})")
        }
        (Some(DeliveryMethod::ClipboardFallback), None) => {
            "Couldn't paste; text is on your clipboard".to_owned()
        }
        (_, _) if truncated => "Pasted".to_owned(),
        (_, _) => "Pasted. Also on your clipboard.".to_owned(),
    };
    if truncated {
        format!("{outcome}. Recording was cut off; check the end")
    } else {
        outcome
    }
}

/// The Overlay event for a Recording whose Delivery succeeded: a check mark
/// when the Transcript was pasted, a calm Copied state when it only reached the
/// clipboard and the user still has to paste.
fn delivered_overlay_event(
    method: Option<DeliveryMethod>,
    fallback_reason: Option<&str>,
    truncated: bool,
) -> (OverlayOutcome, String) {
    if method == Some(DeliveryMethod::ClipboardFallback) {
        return (
            OverlayOutcome::Copied,
            delivered_message(method, fallback_reason, truncated),
        );
    }
    let message = if truncated {
        delivered_message(method, fallback_reason, truncated)
    } else {
        "Pasted".to_owned()
    };
    (OverlayOutcome::Delivered, message)
}

/// Tells the actor this Recording's Delivery landed so the Overlay can confirm
/// it before the slow tail of processing. Sent only once nothing after it can
/// fail the Recording. A closed actor means the daemon is shutting down, and
/// `Completed` still retains the event if this was lost.
async fn announce_delivery(
    actor: &mpsc::Sender<ActorMessage>,
    id: u64,
    correlation_id: &str,
    method: DeliveryMethod,
    fallback_reason: Option<String>,
    truncated: bool,
) {
    let _ = actor
        .send(ActorMessage::DeliveryLanded {
            id,
            correlation_id: correlation_id.to_owned(),
            method,
            fallback_reason,
            truncated,
        })
        .await;
}

/// A value unique to this daemon process launch, used to scope observer event
/// ids per instance. Combining the wall-clock start time with the pid keeps
/// sequential restarts distinct even when they land in the same runtime dir.
fn daemon_instance_id() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ ((std::process::id() as u64) << 32)
}

fn overlay_outcome(error: &BoundaryError) -> OverlayOutcome {
    match error.kind() {
        // Silence can carry Transcript evidence (an outro-only answer), but
        // nothing was held back. Every other error with evidence was.
        BoundaryKind::SilentRecording => OverlayOutcome::SilentRecording,
        _ if error.transcript_failure().is_some() => OverlayOutcome::QualityFailure,
        BoundaryKind::Capture => OverlayOutcome::CaptureFailure,
        BoundaryKind::EmptyRecording => OverlayOutcome::EmptyRecording,
        BoundaryKind::TooShortRecording => OverlayOutcome::TooShortRecording,
        BoundaryKind::RecordingDeadline => OverlayOutcome::RecordingDeadline,
        BoundaryKind::Provider => OverlayOutcome::ProviderFailure,
        BoundaryKind::Delivery => OverlayOutcome::DeliveryFailure,
        _ => OverlayOutcome::OtherFailure,
    }
}

/// A fresh lifecycle evidence skeleton stamped with the Recording's correlation
/// ID, shared by the successful-start, startup-failure, and replay paths.
fn base_evidence(
    recording_id: u64,
    correlation_id: String,
    stages: Vec<LifecycleStage>,
) -> LifecycleEvidence {
    LifecycleEvidence {
        recording_id,
        correlation_id,
        stages,
        delivery_count: 0,
        delivery_method: None,
        delivery_fallback_reason: None,
        streamed_chunk_count: 0,
        source_transcript_providers: Vec::new(),
        first_chunk_ms: None,
        capture_finalized_ms: None,
        truncated_by: None,
        provider_timings_ms: Vec::new(),
        provider_failures: Vec::new(),
        release_to_text_ms: None,
        recording_duration_ms: None,
        stop_to_finalized_ms: None,
        stop_to_delivered_ms: None,
        transcript_selection: None,
        validation_reason: None,
        fallback_reason: None,
        reconciliation_requested: false,
        recovery_attempted: false,
        source_selection_diagnostic: None,
        intent_reconstruction: None,
        confidence_arbitration: None,
        // Replay-only transcript texts; the replay path fills them, live
        // Recordings leave them absent (the history record already carries
        // the same texts).
        source_transcripts: Vec::new(),
        final_transcript: None,
        local_asr: None,
    }
}

fn atomic_millis(value: &AtomicU64) -> Option<u64> {
    let value = value.load(Ordering::SeqCst);
    (value != u64::MAX).then_some(value)
}

fn elapsed_millis(started_at: Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Builds the Deepgram Provider adapter for this daemon. When Deepgram is
/// disabled, a [`DisabledProvider`] stands in: it opens no network, so
/// `begin_recording` skips the real Deepgram start (and its credential load)
/// entirely and the Recording runs Groq-only. Otherwise the controlled test
/// adapter or the live streaming adapter is used, exactly as before.
///
/// `keyterms` is an already-resolved Recording or replay snapshot. This builder
/// never calls `merged_terms()`: the supervised replay tail can rebuild safely
/// without filesystem I/O or fallible logging. `language` is the Recording's
/// already-resolved transcription-language snapshot, shared with Groq and the
/// EnglishEligibility declaration.
fn build_deepgram_provider(
    deepgram_enabled: bool,
    controlled: bool,
    keyterms: &[String],
    language: &str,
    reaper: &ProviderReaper,
) -> Box<dyn TranscriptProvider> {
    if !deepgram_enabled {
        Box::new(DisabledProvider::new(Provider::Deepgram))
    } else {
        local_routing::note_cloud_capability_used();
        if controlled {
            Box::new(ControlledProvider::from_env(Provider::Deepgram))
        } else {
            Box::new(DeepgramProvider::with_keyterms_and_language(
                reaper.clone(),
                keyterms.to_vec(),
                language.to_owned(),
            ))
        }
    }
}

/// Builds Groq from the same pre-resolved snapshot as Deepgram. Controlled
/// tests do not issue Whisper requests, so their provider has no prompt.
fn build_groq_provider(
    controlled: bool,
    whisper_prompt: String,
    language: String,
    reaper: &ProviderReaper,
) -> Box<dyn TranscriptProvider> {
    local_routing::note_cloud_capability_used();
    if controlled {
        Box::new(ControlledProvider::from_env(Provider::Groq))
    } else {
        Box::new(GroqProvider::with_prompt_and_language(
            reaper.clone(),
            whisper_prompt,
            language,
        ))
    }
}

/// Starts a Recording. If a later step of the start sequence fails, everything
/// already started is handed back in the failure so the actor can run the
/// aborts off its loop and only become reusable once they acknowledge.
fn begin_recording(
    capture: &mut Box<dyn AudioCapture>,
    deepgram: &mut Box<dyn TranscriptProvider>,
    groq: &mut Box<dyn TranscriptProvider>,
    id: u64,
) -> Result<(Box<dyn ActiveCapture>, ProviderStreams), StartFailure> {
    let active_capture = match capture.begin(id) {
        Ok(active_capture) => active_capture,
        Err(error) => {
            return Err(StartFailure {
                error,
                capture: None,
                provider_stream: None,
                failed_provider: None,
            });
        }
    };
    let deepgram_stream = match deepgram.start(id) {
        Ok(stream) => stream,
        Err(error) => {
            return Err(StartFailure {
                error,
                capture: Some(active_capture),
                provider_stream: None,
                failed_provider: Some(Provider::Deepgram),
            });
        }
    };
    let groq_stream = match groq.start(id) {
        Ok(stream) => stream,
        Err(error) => {
            return Err(StartFailure {
                error,
                capture: Some(active_capture),
                provider_stream: Some(deepgram_stream),
                failed_provider: Some(Provider::Groq),
            });
        }
    };
    Ok((
        active_capture,
        ProviderStreams {
            deepgram: deepgram_stream,
            groq: groq_stream,
        },
    ))
}

/// Aborts everything a failed start already started, off the actor loop, then
/// acknowledges completion so the actor can leave Recovering. Abort failures
/// and timeouts are surfaced into local diagnostics rather than discarded.
async fn recover_failed_start(
    id: u64,
    correlation: String,
    failure: StartFailure,
    actor: mpsc::Sender<ActorMessage>,
    reaper: ProviderReaper,
) {
    let StartFailure {
        capture,
        provider_stream,
        ..
    } = failure;
    let correlation = correlation.as_str();
    let capture_abort = async {
        if let Some(capture) = capture {
            match timeout(RECOVERY_ABORT_DEADLINE, capture.abort()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    eprintln!(
                        "Recording {id} [{correlation}]: capture abort failed: {}",
                        error.diagnostic()
                    );
                }
                Err(_) => {
                    eprintln!("Recording {id} [{correlation}]: capture abort timed out")
                }
            }
        }
    };
    let provider_abort = async {
        if let Some(stream) = provider_stream {
            match timeout(RECOVERY_ABORT_DEADLINE, stream.abort()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    eprintln!(
                        "Recording {id} [{correlation}]: provider abort failed: {}",
                        error.diagnostic()
                    );
                }
                Err(_) => {
                    eprintln!("Recording {id} [{correlation}]: provider abort timed out")
                }
            }
        }
    };
    tokio::join!(capture_abort, provider_abort);
    // A timed-out capture/provider abort dropped its adapter above, adopting
    // still-live cleanup into the reaper. Drain to completion before
    // acknowledging: Recovered alone permits the Idle transition.
    reaper.drain_to_completion(RECOVERY_ABORT_DEADLINE).await;
    let _ = actor.send(ActorMessage::Recovered(id)).await;
}

/// Awaits a capture abort with a bounded deadline, folding any abort failure or
/// timeout into the originating diagnostic so it is never silently dropped.
async fn bounded_abort(capture: Box<dyn ActiveCapture>, cause: BoundaryError) -> BoundaryError {
    match timeout(RECOVERY_ABORT_DEADLINE, capture.abort()).await {
        Ok(Ok(())) => cause,
        Ok(Err(abort_error)) => combine_capture_abort(cause, abort_error),
        Err(_) => {
            // Preserve any provider-failure evidence the cause carried (e.g. a
            // Streaming failure that aborted the Recording) into the new error.
            let failures = cause.provider_failures().to_vec();
            BoundaryError::new(
                cause.kind(),
                format!("{}; capture abort timed out", cause.diagnostic()),
            )
            .with_provider_failures(failures)
        }
    }
}

/// Aborts BOTH the still-live capture and the provider coordinator when a
/// Recording fails, concurrently and bounded: dropping the coordinator would
/// detach its spawned provider work, leaving requests from the failed
/// Recording live while the next Recording is accepted.
async fn abort_recording_work(
    capture: Box<dyn ActiveCapture>,
    providers: ProviderCoordinator,
    cause: BoundaryError,
) -> BoundaryError {
    let (cause, provider_result) = tokio::join!(
        bounded_abort(capture, cause),
        timeout(RECOVERY_ABORT_DEADLINE, providers.abort())
    );
    match provider_result {
        Ok(Ok(())) => cause,
        Ok(Err(error)) => {
            let failures = cause.provider_failures().to_vec();
            BoundaryError::new(
                cause.kind(),
                format!(
                    "{}; provider abort failed: {}",
                    cause.diagnostic(),
                    error.diagnostic()
                ),
            )
            .with_provider_failures(failures)
        }
        Err(_) => {
            let failures = cause.provider_failures().to_vec();
            BoundaryError::new(
                cause.kind(),
                format!("{}; provider abort timed out", cause.diagnostic()),
            )
            .with_provider_failures(failures)
        }
    }
}

fn combine_capture_abort(cause: BoundaryError, abort_error: BoundaryError) -> BoundaryError {
    let failures = cause.provider_failures().to_vec();
    BoundaryError::new(
        cause.kind(),
        format!(
            "{}; capture abort failed: {}",
            cause.diagnostic(),
            abort_error.diagnostic()
        ),
    )
    .with_provider_failures(failures)
}

/// Owns the live capture and provider coordinator during a Recording, feeding
/// every captured chunk to BOTH providers as it arrives, until the Recording is
/// stopped. Hands ownership back so the stop path can finalize and complete.
async fn capture_pump(
    id: u64,
    mut capture: Box<dyn ActiveCapture>,
    mut providers: ProviderCoordinator,
    mut stop_rx: oneshot::Receiver<()>,
    counter: Arc<AtomicU32>,
    first_chunk_ms: Arc<AtomicU64>,
    started_at: Instant,
    actor: mpsc::Sender<ActorMessage>,
) -> PumpOutput {
    let mut stream_error = None;
    let mut capture_limit = None;
    loop {
        tokio::select! {
            biased;
            _ = &mut stop_rx => break,
            result = capture.next_chunk() => match result {
                Ok(Some(chunk)) => {
                    // The provider send must also race the stop signal: a
                    // stalled provider send must never prevent the pump from
                    // observing stop and releasing the Recording.
                    tokio::select! {
                        biased;
                        _ = &mut stop_rx => break,
                        sent = providers.stream_audio(chunk) => match sent {
                            Ok(()) => {
                                counter.fetch_add(1, Ordering::SeqCst);
                                let _ = first_chunk_ms.compare_exchange(
                                    u64::MAX,
                                    elapsed_millis(started_at),
                                    Ordering::SeqCst,
                                    Ordering::SeqCst,
                                );
                            }
                            Err(error) => {
                                stream_error = Some(error);
                                break;
                            }
                        },
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    if error.kind() == BoundaryKind::RecordingDeadline {
                        capture_limit = Some(CaptureLimit::RecordingDeadline);
                    } else {
                        stream_error = Some(error);
                    }
                    break;
                }
            },
        }
    }
    let _ = actor.send(ActorMessage::PumpTerminated(id)).await;
    PumpOutput {
        capture,
        providers,
        stream_error,
        capture_limit,
    }
}

async fn process_recording(
    recording: ActiveRecording,
    mut validator: Box<dyn TranscriptValidator>,
    mut delivery: Box<dyn DeliveryAdapter>,
    diagnostics: Option<Arc<DiagnosticStore>>,
    debug_capture: bool,
    deepgram_enabled: bool,
    reaper: ProviderReaper,
    grammar_adapter: Option<MinimalGrammarAdapter>,
    dpr_enabled: bool,
    dpr_client: Option<DprCloudClient>,
    actor: mpsc::Sender<ActorMessage>,
) -> RecordingResult {
    let utterance_end = Instant::now();
    let ActiveRecording {
        id,
        stop_tx,
        pump,
        chunk_counter,
        first_chunk_ms,
        level_ring: _,
        started_at,
        deadline_clock: _,
        writing_mode,
        rendering_policy,
        tone,
        asr_mode,
        dictionary_terms,
        languages,
        mut evidence,
    } = recording;
    let _ = stop_tx.send(());
    // `utterance_end` (stamped above, the instant the actor handed the stopped
    // Recording off) anchors every stop-anchored telemetry field, so they
    // exclude the user's speech duration — unlike the deprecated
    // `release_to_text_ms`, which is measured from `started_at`.
    evidence.recording_duration_ms = Some(
        stop_anchored_timings(started_at, utterance_end, utterance_end, utterance_end)
            .recording_duration_ms,
    );
    let pump = pump.await;
    evidence.streamed_chunk_count = chunk_counter.load(Ordering::SeqCst);
    evidence.first_chunk_ms = atomic_millis(&first_chunk_ms);
    let correlation_id = evidence.correlation_id.clone();
    let PumpOutput {
        mut capture,
        providers,
        stream_error,
        capture_limit,
    } = match pump {
        Ok(output) => output,
        Err(join_error) => {
            evidence.stages.push(LifecycleStage::CaptureAborted);
            let error = BoundaryError::new(
                BoundaryKind::Capture,
                format!("capture pump task failed: {join_error}"),
            );
            let mut provider_failures = Vec::new();
            let local_asr = if asr_mode == AsrMode::Local {
                local_routing::abandon_live(&correlation_id);
                local_routing::current_local_asr_error(error.public_message())
            } else {
                account_for_missing_providers(&[], &mut provider_failures, error.diagnostic());
                if !deepgram_enabled {
                    normalize_disabled_deepgram(&mut provider_failures);
                }
                None
            };
            let record = diagnostic_record(
                &evidence,
                Vec::new(),
                provider_failures,
                None,
                None,
                None,
                None,
                Some(&error),
                local_asr,
            );
            if let Some(store) = diagnostics.as_ref()
                && let Err(record_error) = store.record(record)
            {
                eprintln!("Recording {id}: writing diagnostics failed: {record_error}");
            }
            return RecordingResult {
                result: Err(error),
                evidence,
                validator,
                delivery,
            };
        }
    };

    // Local diagnostic evidence collected alongside the lifecycle evidence and
    // persisted to bounded local history once the Recording completes. Raw audio
    // is captured only when the user explicitly enabled debug capture.
    let mut source_records: Vec<SourceTranscriptRecord> = Vec::new();
    let mut provider_failures: Vec<ProviderFailure> = Vec::new();
    let mut final_transcript: Option<String> = None;
    let mut smart_writing: Option<SmartWritingDiagnostic> = None;
    let mut dpr: Option<DprDiagnostic> = None;
    let mut local_asr = None;
    let mut debug_audio = None;

    let result = async {
        if let Some(error) = stream_error {
            evidence.stages.push(LifecycleStage::CaptureAborted);
            return Err(abort_recording_work(capture, providers, error).await);
        }
        let audio = match capture.finish().await {
            Ok(audio) => audio,
            Err(error) => {
                evidence.stages.push(LifecycleStage::CaptureAborted);
                return Err(abort_recording_work(capture, providers, error).await);
            }
        };
        let audio = match capture_limit {
            Some(limit) => audio.with_truncation(limit),
            None => audio,
        };
        evidence.truncated_by = audio.truncated_by();
        evidence.capture_finalized_ms = Some(elapsed_millis(started_at));
        evidence.stages.push(LifecycleStage::CaptureFinalized);
        if debug_capture && let Some(store) = diagnostics.as_ref() {
            match store.store_debug_audio(&correlation_id, audio.pcm_s16le_mono_16khz()) {
                Ok(record) => debug_audio = Some(record),
                Err(error) => eprintln!("Recording {id}: debug audio capture failed: {error}"),
            }
        }
        if asr_mode == AsrMode::Local {
            let pcm = audio.pcm_s16le_mono_16khz().to_vec();
            let _ = providers.abort().await;
            let rec_id = correlation_id.clone();
            let recovery = local_recovery::enabled();
            // Same DPR gate as Cloud below; the Local tail applies English
            // eligibility from the Local model's language.
            let formatting = local_routing::LocalFormatting::new(
                writing_mode,
                dpr_enabled.then_some(rendering_policy),
            );
            match local_routing::finish_local_stop(&rec_id, pcm, formatting, recovery) {
                Ok(LocalStopResult::NoText {
                    reason,
                    local_asr: asr,
                }) => {
                    local_asr = Some(asr);
                    evidence.stages.push(LifecycleStage::ValidationCompleted);
                    return Err(BoundaryError::new(BoundaryKind::SilentRecording, reason));
                }
                Ok(LocalStopResult::Transcript {
                    text,
                    local_asr: asr,
                }) => {
                    let text = voisu_core::apply_tone(&text, tone);
                    local_asr = Some(asr);
                    evidence.stages.push(LifecycleStage::ValidationCompleted);
                    let finalized_at = Instant::now();
                    let mut authorized = CorrelationAuthorizedDelivery {
                        inner: delivery.as_mut(),
                        actor: actor.clone(),
                        recording_id: id,
                        correlation_id: correlation_id.clone(),
                    };
                    let outcome = authorized.deliver(Transcript(text.clone())).await?;
                    let method = outcome.method;
                    local_routing::apply_local_delivery_evidence(
                        &mut evidence,
                        outcome,
                        started_at,
                        utterance_end,
                        finalized_at,
                    );
                    local_routing::finish_delivery(&rec_id, &text, recovery).map_err(|error| {
                        BoundaryError::new(BoundaryKind::Delivery, error.message())
                    })?;
                    announce_delivery(
                        &actor,
                        id,
                        &correlation_id,
                        method,
                        evidence.delivery_fallback_reason.clone(),
                        evidence.truncated_by.is_some(),
                    )
                    .await;
                    final_transcript = Some(text);
                    return Ok(());
                }
                Err(error) => {
                    local_asr = local_routing::current_local_asr_error(error.message().as_str());
                    local_routing::mark_recovery_failed(&rec_id, recovery);
                    local_routing::abandon_live(&rec_id);
                    return Err(
                        BoundaryError::new(BoundaryKind::Validation, error.message())
                            .with_public_message("The Local engine failed"),
                    );
                }
            }
        }
        let english_eligible =
            languages.english_eligibility() == EnglishEligibilityOutcome::Eligible;
        let grammar_enabled = writing_mode == WritingMode::Smart && grammar_adapter.is_some();
        let dpr_owns_formatting = dpr_enabled && english_eligible;
        let grammar_credential_needed =
            grammar_enabled && (!dpr_owns_formatting || voisu_app::config::qwen_format_enabled());
        let dpr_credential_needed = dpr_owns_formatting
            && voisu_app::config::qwen_format_enabled()
            && rendering_policy != RenderingPolicy::Natural
            && dpr_client.is_some();
        let (completed, grammar_capability, credential_evidence) =
            complete_with_grammar_capability(
                providers,
                audio,
                grammar_credential_needed || dpr_credential_needed,
                &reaper,
            )
            .await?;
        provider_failures = completed.provider_failures;
        evidence.provider_timings_ms = completed.timings_ms;
        // Hand the validator the word-level confidence evidence the providers
        // retained BEFORE validation: the user-vocabulary correction gate needs
        // it when the final Transcript turns out to be the Deepgram source.
        validator.set_word_confidences(completed.word_confidences);
        let sources = completed.sources;
        let dpr_source_snapshot = sources.clone();
        evidence.source_transcript_providers =
            sources.iter().map(|source| source.provider).collect();
        source_records = sources.iter().map(SourceTranscriptRecord::new).collect();
        evidence.stages.push(LifecycleStage::ProvidersCompleted);
        // Classify Source Transcripts (outro / pure-hallucination sanitization),
        // then always validate before any Delivery or DPR formatting. The prior
        // DPR branch synthesized a successful TranscriptDecision from local
        // source selection and skipped the validator entirely.
        let sanitized_sources = sanitize_source_transcripts(dpr_source_snapshot.clone());
        let prepared = match validator.prepare(sanitized_sources.clone()).await {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Some(failure) = error.transcript_failure() {
                    evidence.validation_reason = Some(failure.validation_reason.clone());
                    evidence.fallback_reason = failure.fallback_reason.clone();
                    evidence.reconciliation_requested = failure.reconciliation_requested;
                    evidence.recovery_attempted = failure.recovery_attempted;
                    evidence.source_selection_diagnostic =
                        Some(failure.source_selection_diagnostic.clone());
                } else {
                    evidence.validation_reason = Some(error.diagnostic().to_owned());
                }
                return Err(silence_needs_every_provider(
                    error,
                    &provider_failures,
                    deepgram_enabled,
                ));
            }
        };
        // Eligibility and deterministic fallback selection are complete before
        // this stage and clock. Only the bounded model request follows it.
        evidence.stages.push(LifecycleStage::ValidationCompleted);
        let validation_completed = Instant::now();
        let reconstruction_started = Instant::now();
        let decision = match prepared {
            PreparedTranscriptDecision::Ready(decision) => decision,
            PreparedTranscriptDecision::Reconstruct(attempt) => {
                match validator.reconstruct(attempt).await {
                    Ok(decision) => decision,
                    Err(error) => {
                        if let Some(failure) = error.transcript_failure() {
                            evidence.validation_reason = Some(failure.validation_reason.clone());
                            evidence.fallback_reason = failure.fallback_reason.clone();
                            evidence.reconciliation_requested = failure.reconciliation_requested;
                            evidence.recovery_attempted = failure.recovery_attempted;
                            evidence.source_selection_diagnostic =
                                Some(failure.source_selection_diagnostic.clone());
                        } else {
                            evidence.validation_reason = Some(error.diagnostic().to_owned());
                        }
                        return Err(error);
                    }
                }
            }
        };
        // The transcript is now settled: validation and any reconciliation (the
        // late-reconstruction window) have resolved and the delivered text is
        // known. Measured from the stop, so it excludes speech duration.
        let finalized_at = Instant::now();
        let timings = stop_anchored_timings(started_at, utterance_end, finalized_at, finalized_at);
        evidence.recording_duration_ms = Some(timings.recording_duration_ms);
        evidence.stop_to_finalized_ms = Some(timings.stop_to_finalized_ms);
        if let Some(attempt) = &decision.intent_reconstruction {
            evidence.intent_reconstruction = Some(IntentReconstructionDiagnostic {
                model: voisu_app::system::DEFAULT_GROQ_RECONCILIATION_MODEL.to_owned(),
                eligibility: attempt.eligibility,
                outcome: attempt.outcome,
                elapsed_ms: u64::try_from(reconstruction_started.elapsed().as_millis())
                    .unwrap_or(u64::MAX),
                candidate: attempt.candidate.clone(),
            });
        }
        evidence.transcript_selection = Some(decision.selection);
        evidence.source_selection_diagnostic = Some(decision.source_selection_diagnostic.clone());
        evidence.validation_reason = Some(decision.validation_reason);
        evidence.fallback_reason = decision.fallback_reason;
        evidence.reconciliation_requested = decision.reconciliation_requested;
        evidence.recovery_attempted = decision.recovery_attempted;
        evidence.confidence_arbitration = decision.confidence_arbitration;
        let dictionary_refs: Vec<&str> = dictionary_terms.iter().map(String::as_str).collect();
        // Formatting uses the validated Transcript text, not a re-selected raw
        // source. Compose evidence still comes from sanitized provider sources.
        let dpr_context = if dpr_enabled && english_eligible {
            dpr_source_context(&sanitized_sources, &dictionary_terms)
        } else {
            None
        };
        let mut authorized_delivery = CorrelationAuthorizedDelivery {
            inner: delivery.as_mut(),
            actor: actor.clone(),
            recording_id: id,
            correlation_id: correlation_id.clone(),
        };
        let delivery_outcome = if let Some(context) = dpr_context {
            let selected_source = decision.transcript.0.as_str();
            let protected_tokens = dpr_protected_tokens(selected_source, &dictionary_terms);
            let protected_token_refs: Vec<&str> =
                protected_tokens.iter().map(String::as_str).collect();
            let cloud = match (dpr_client.as_ref(), grammar_capability.as_ref()) {
                (Some(client), Some(GrammarCapability::Ready(ready))) => {
                    DprCloudCapability::Ready {
                        boundary: client,
                        credential: ready.credential(),
                    }
                }
                _ => DprCloudCapability::Unavailable,
            };
            let small_edit_contract = voisu_app::config::qwen_format_enabled();
            let clock = match dpr_pipeline_clock_origin(small_edit_contract) {
                DprPipelineClockOrigin::ValidationCompleted => {
                    SystemDprPipelineClock::from_validation_completed(validation_completed)
                }
                DprPipelineClockOrigin::UtteranceEnd => {
                    SystemDprPipelineClock::from_utterance_end(utterance_end)
                }
            };
            let transformed = dpr_transform_and_deliver(
                DprTransformInput {
                    selected_source,
                    sources: &context.sources,
                    source_selection: &context.source_selection,
                    provider_state: context.provider_state,
                    policy: rendering_policy,
                    english_eligible,
                    surface_hint: None,
                    process_hint: None,
                    timing: None,
                    protected_tokens: &protected_token_refs,
                    cloud,
                    clock: &clock,
                    small_edit_contract,
                    tone,
                },
                &mut authorized_delivery,
            )
            .await;
            dpr = Some(transformed.diagnostic);
            final_transcript = Some(transformed.rendered);
            transformed.delivery?
        } else {
            let grammar = match (grammar_adapter.as_ref(), grammar_capability.as_ref()) {
                (Some(adapter), Some(GrammarCapability::Ready(ready))) => {
                    GrammarGateCapability::Ready {
                        boundary: adapter,
                        bearer_token: ready.credential().expose_to_boundary(),
                    }
                }
                _ => GrammarGateCapability::Unavailable,
            };
            let transformed = final_transform_and_deliver(
                FinalTransformInput {
                    validated_transcript: &decision.transcript.0,
                    writing_mode,
                    languages: &languages,
                    grammar,
                    dictionary_terms: &dictionary_refs,
                    protected_names: &[],
                    credential: credential_evidence,
                    tone,
                },
                &mut authorized_delivery,
            )
            .await;
            final_transcript = Some(transformed.rendered);
            smart_writing = Some(transformed.diagnostic);
            transformed.delivery?
        };
        evidence.delivery_count += 1;
        evidence.delivery_method = Some(delivery_outcome.method);
        evidence.delivery_fallback_reason = delivery_outcome.fallback_reason;
        evidence.release_to_text_ms = Some(elapsed_millis(started_at));
        let delivered_at = Instant::now();
        let timings = stop_anchored_timings(started_at, utterance_end, finalized_at, delivered_at);
        evidence.recording_duration_ms = Some(timings.recording_duration_ms);
        evidence.stop_to_finalized_ms = Some(timings.stop_to_finalized_ms);
        evidence.stop_to_delivered_ms = Some(timings.stop_to_delivered_ms);
        evidence.stages.push(LifecycleStage::DeliveryCompleted);
        announce_delivery(
            &actor,
            id,
            &correlation_id,
            delivery_outcome.method,
            evidence.delivery_fallback_reason.clone(),
            evidence.truncated_by.is_some(),
        )
        .await;
        Ok(())
    }
    .await;
    // A Local capture that failed before inference (stream error, capture
    // finish) still reserves the worker; once inference ran this is a no-op.
    if asr_mode == AsrMode::Local && result.is_err() {
        local_routing::abandon_live(&correlation_id);
    }

    // On a failure that produced no usable Source Transcript (both providers
    // failed completion, a streaming failure aborted the Recording, or a
    // deadline cleanup failed), the coordinator attached the per-provider
    // failure evidence to the error rather than to a ProviderCompletion. Recover
    // it here so history shows each provider's absence instead of a bare error.
    // Local ASR does not occupy Groq/Deepgram slots, so cloud accounting stays
    // off that path; the selected model is recorded on `local_asr`.
    if asr_mode != AsrMode::Local {
        if let Some(error) = result.as_ref().err() {
            if provider_failures.is_empty() {
                provider_failures = error.provider_failures().to_vec();
            }
            // Every configured provider must end with EITHER a Source Transcript or
            // a failure entry. On a capture-abort or a one-sided streaming failure,
            // the provider(s) that merely got torn down have neither yet, so record
            // them as Aborted — no silent absence on any exit path.
            account_for_missing_providers(
                &source_records,
                &mut provider_failures,
                error.diagnostic(),
            );
        }

        // Deepgram was disabled for this Recording: whatever the completion, abort,
        // or torn-down accounting recorded above (Completion when the barrier
        // resolved instantly, Aborted on a capture/streaming failure that never
        // reached the barrier), collapse it to the single canonical NotStarted
        // record on EVERY exit path — success or failure — so a Groq-only Recording
        // always shows why only one source ran.
        if !deepgram_enabled {
            normalize_disabled_deepgram(&mut provider_failures);
        }
    } else if local_asr.is_none() {
        local_asr = result
            .as_ref()
            .err()
            .and_then(|error| local_routing::current_local_asr_error(error.public_message()));
    }
    evidence.local_asr = local_asr.clone();

    let record = diagnostic_record(
        &evidence,
        source_records,
        provider_failures,
        final_transcript,
        debug_audio,
        smart_writing,
        dpr,
        result.as_ref().err(),
        local_asr,
    );
    if let Some(store) = diagnostics.as_ref()
        && let Err(error) = store.record(record)
    {
        eprintln!("Recording {id}: writing diagnostics failed: {error}");
    }

    RecordingResult {
        result,
        evidence,
        validator,
        delivery,
    }
}

async fn authorize_delivery(
    actor: &mpsc::Sender<ActorMessage>,
    id: u64,
    correlation_id: String,
) -> Result<(), BoundaryError> {
    let (reply, authorized) = oneshot::channel();
    actor
        .send(ActorMessage::AuthorizeDelivery {
            id,
            correlation_id,
            reply,
        })
        .await
        .map_err(|_| {
            BoundaryError::new(
                BoundaryKind::Delivery,
                "active Recording correlation unavailable",
            )
        })?;
    match authorized.await {
        Ok(true) => Ok(()),
        _ => Err(BoundaryError::new(
            BoundaryKind::Delivery,
            "active Recording correlation changed before Delivery",
        )),
    }
}

/// Keeps the active-Recording check adjacent to the one irreversible Delivery
/// call, after every optional formatting path has completed.
struct CorrelationAuthorizedDelivery<'a> {
    inner: &'a mut dyn DeliveryAdapter,
    actor: mpsc::Sender<ActorMessage>,
    recording_id: u64,
    correlation_id: String,
}

impl DeliveryAdapter for CorrelationAuthorizedDelivery<'_> {
    fn deliver(&mut self, transcript: Transcript) -> BoundaryFuture<'_, DeliveryOutcome> {
        Box::pin(async move {
            let correlation_id =
                if std::env::var_os("VOISU_TEST_STALE_DELIVERY_CORRELATION").is_some() {
                    format!("{}-stale", self.correlation_id)
                } else {
                    self.correlation_id.clone()
                };
            authorize_delivery(&self.actor, self.recording_id, correlation_id).await?;
            self.inner.deliver(transcript).await
        })
    }
}

/// Poll provider completion and Architecture A credential preparation in one
/// owned concurrent machine. A provider error cancels and terminally reaps prep;
/// a panic is caught, reaped, and converted to a processing error. Only a
/// terminal Ready/Unavailable capability can escape toward Validation.
async fn complete_with_grammar_capability(
    providers: ProviderCoordinator,
    audio: CapturedAudio,
    grammar_enabled: bool,
    reaper: &ProviderReaper,
) -> Result<
    (
        ProviderCompletion,
        Option<GrammarCapability>,
        CredentialGateEvidence,
    ),
    BoundaryError,
> {
    if !grammar_enabled {
        return Ok((
            providers.complete_with_timings(audio).await?,
            None,
            CredentialGateEvidence::default(),
        ));
    }

    let lane = reaper.credential_lane().clone();
    let entry = lane.register();
    let mut owner = CredentialPreparationOwner::new(Arc::clone(&entry), lane, Provider::Groq);
    let prep_started = Instant::now();
    let provider_future = Box::pin(providers.complete_with_timings(audio));
    let prep_future = Box::pin(owner.poll_outcome());

    enum ConcurrentOutcome {
        Complete(ProviderCompletion, GrammarCapability),
        ProviderError(BoundaryError),
        Panic,
    }
    let concurrent = {
        let first = AssertUnwindSafe(select(provider_future, prep_future))
            .catch_unwind()
            .await;
        match first {
            Ok(Either::Left((provider_result, remaining_prep))) => match provider_result {
                Ok(completed) => match AssertUnwindSafe(remaining_prep).catch_unwind().await {
                    Ok(capability) => ConcurrentOutcome::Complete(completed, capability),
                    Err(_) => ConcurrentOutcome::Panic,
                },
                Err(error) => {
                    drop(remaining_prep);
                    ConcurrentOutcome::ProviderError(error)
                }
            },
            Ok(Either::Right((capability, remaining_provider))) => {
                match AssertUnwindSafe(remaining_provider).catch_unwind().await {
                    Ok(Ok(completed)) => ConcurrentOutcome::Complete(completed, capability),
                    Ok(Err(error)) => ConcurrentOutcome::ProviderError(error),
                    Err(_) => ConcurrentOutcome::Panic,
                }
            }
            Err(_) => ConcurrentOutcome::Panic,
        }
    };
    let (completed, capability) = match concurrent {
        ConcurrentOutcome::Complete(completed, capability) => (completed, capability),
        ConcurrentOutcome::ProviderError(error) => {
            let _ = owner.cancel_and_drive_terminal().await;
            return Err(error);
        }
        ConcurrentOutcome::Panic => {
            let _ = owner.cancel_and_drive_terminal().await;
            return Err(BoundaryError::new(
                BoundaryKind::Validation,
                "provider or grammar credential preparation panicked",
            )
            .with_public_message("Couldn't read your keys"));
        }
    };
    let credential = CredentialGateEvidence {
        prep_latency_ms: Some(elapsed_millis(prep_started)),
        reap_watchdog_crossed: entry.watchdog_overrun_logged(),
    };
    Ok((completed, Some(capability), credential))
}

/// Awaits the supervised Recording processing task and reports Completed on
/// EVERY path. If processing panicked, its adapters were dropped with the task,
/// so the supervisor rebuilds the stateless adapters, records a failed Recording,
/// and returns the actor to Idle instead of leaving it wedged in Processing.
async fn supervise_recording(
    processing: JoinHandle<RecordingResult>,
    controlled: bool,
    deepgram_enabled: bool,
    delivery_mode: DeliveryMode,
    configured_providers: Vec<Provider>,
    panic_evidence: LifecycleEvidence,
    reply: Option<oneshot::Sender<Response>>,
    publish_terminal_outcome: bool,
    actor: mpsc::Sender<ActorMessage>,
    diagnostics: Option<Arc<DiagnosticStore>>,
    reaper: ProviderReaper,
) {
    let id = panic_evidence.recording_id;
    let recording = match processing.await {
        Ok(result) => result,
        Err(join_error) => {
            log_best_effort(format_args!(
                "Recording {id}: processing task failed: {join_error}"
            ));
            let error = BoundaryError::new(
                BoundaryKind::Validation,
                format!("Recording processing task failed at an unknown point: {join_error}"),
            )
            .with_public_message("Recording processing failed at an unknown point");
            let mut provider_failures: Vec<ProviderFailure> = configured_providers
                .into_iter()
                .map(|provider| {
                    ProviderFailure::new(
                        provider,
                        ProviderFailureStage::Aborted,
                        "provider outcome is unknown: the Recording processing task failed",
                    )
                })
                .collect();
            // A disabled Deepgram never ran, so even when processing panicked its
            // history entry must read as the canonical NotStarted, not Aborted.
            if !deepgram_enabled {
                normalize_disabled_deepgram(&mut provider_failures);
            }
            let record = diagnostic_record(
                &panic_evidence,
                Vec::new(),
                provider_failures,
                None,
                None,
                None,
                None,
                Some(&error),
                None,
            );
            if let Some(store) = diagnostics.as_ref()
                && let Err(record_error) = store.record(record)
            {
                log_best_effort(format_args!(
                    "Recording {id}: writing diagnostics failed: {record_error}"
                ));
            }
            let (validator, delivery) =
                rebuild_recording_adapters(controlled, delivery_mode, &reaper);
            RecordingResult {
                result: Err(error),
                evidence: panic_evidence,
                validator,
                delivery,
            }
        }
    };
    // Every capture/provider adapter has completed or dropped now, including
    // cleanup dropped by a panic and adopted into the reaper. Drain to
    // completion before acknowledging: Completed alone permits the Idle
    // transition, so a new Recording cannot overlap this Recording's blocking
    // cleanup even when one bounded drain pass expires.
    let completion_stall = env_millis("VOISU_TEST_COMPLETION_STALL_MS");
    if controlled && !completion_stall.is_zero() {
        // Test hook: a slow tail after Delivery (diagnostics, reaper drain),
        // during which the Overlay must already show the outcome.
        tokio::time::sleep(completion_stall).await;
    }
    reaper.drain_credential_lane().await;
    reaper.drain_to_completion(RECOVERY_ABORT_DEADLINE).await;
    let _ = actor
        .send(ActorMessage::Completed(Box::new(Completion {
            id,
            result: recording.result,
            evidence: recording.evidence,
            validator: recording.validator,
            delivery: recording.delivery,
            reply,
            publish_terminal_outcome,
        })))
        .await;
}

/// Writes a diagnostic line to stderr, swallowing any write failure: a stderr
/// write failure must not panic on the guaranteed-completion supervisor path.
fn log_best_effort(message: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{message}");
}

fn rebuild_recording_adapters(
    controlled: bool,
    delivery_mode: DeliveryMode,
    reaper: &ProviderReaper,
) -> (Box<dyn TranscriptValidator>, Box<dyn DeliveryAdapter>) {
    let intent_reconstruction = voisu_app::config::intent_reconstruction_enabled();
    if controlled {
        (
            Box::new(ControlledValidator::from_env(intent_reconstruction)),
            Box::new(ControlledDelivery),
        )
    } else {
        (
            if intent_reconstruction {
                Box::new(MergeResultValidator::intent_reconstruction(reaper.clone()))
            } else {
                Box::new(MergeResultValidator::new(reaper.clone()))
            },
            build_delivery_adapter(false, delivery_mode).0,
        )
    }
}

/// Builds the Delivery adapter from the daemon-start mode. The environment
/// override is an emergency opt-out and deliberately wins over persisted
/// configuration, matching the Deepgram toggle's precedence shape.
///
/// `Paste` presses the user's own paste shortcut on Hyprland (whose portal
/// offers no keyboard control) and uses the RemoteDesktop portal everywhere
/// else. `Copy` only puts the Transcript on the clipboard.
fn build_delivery_adapter(
    controlled: bool,
    delivery_mode: DeliveryMode,
) -> (Box<dyn DeliveryAdapter>, PasteReadiness) {
    let copy_only = PasteReadiness {
        action: PasteActionState::ClipboardOnly,
        backend: PasteBackend::NotRequired,
        shortcut: None,
    };
    if controlled {
        // The controlled adapter has no paste side effect; model the
        // configured mode without probing the live desktop.
        let paste = match delivery_mode {
            DeliveryMode::Copy => copy_only,
            DeliveryMode::Paste => PasteReadiness::portal(),
        };
        return (Box::new(ControlledDelivery), paste);
    }
    match delivery_mode {
        DeliveryMode::Copy => (
            Box::new(PortalClipboardDelivery::clipboard_only_with_reason(
                Box::new(WlClipboard),
                COPY_MODE_REASON,
            )),
            copy_only,
        ),
        DeliveryMode::Paste if std::env::var_os("VOISU_DISABLE_DIRECT_DELIVERY").is_some() => (
            Box::new(PortalClipboardDelivery::clipboard_only_with_reason(
                Box::new(WlClipboard),
                "pasting turned off by VOISU_DISABLE_DIRECT_DELIVERY",
            )),
            copy_only,
        ),
        DeliveryMode::Paste if voisu_app::hyprland_bindings::hyprland_press_path_available() => {
            match voisu_app::hyprland_bindings::discover_live_paste_action() {
                Some(action) => {
                    let path = action.path_label();
                    eprintln!("Paste: {path}");
                    let shortcut = Some(path);
                    (
                        Box::new(PortalClipboardDelivery::with_hyprland_paste(action)),
                        PasteReadiness {
                            action: PasteActionState::Verified,
                            backend: PasteBackend::Hyprland,
                            shortcut,
                        },
                    )
                }
                None => {
                    eprintln!("No paste shortcut in Hyprland config; Voisu will copy only");
                    (
                        Box::new(PortalClipboardDelivery::clipboard_only()),
                        PasteReadiness {
                            backend: PasteBackend::Unavailable,
                            ..copy_only
                        },
                    )
                }
            }
        }
        DeliveryMode::Paste => (
            Box::new(PortalClipboardDelivery::default()),
            PasteReadiness::portal(),
        ),
    }
}

/// What the daemon reports about its paste path, captured when it builds the
/// Delivery adapter.
#[derive(Clone, Debug)]
struct PasteReadiness {
    action: PasteActionState,
    backend: PasteBackend,
    shortcut: Option<String>,
}

impl PasteReadiness {
    /// Paste through the RemoteDesktop portal, with no Hyprland shortcut.
    fn portal() -> Self {
        Self {
            action: PasteActionState::NotRequired,
            backend: PasteBackend::NotRequired,
            shortcut: None,
        }
    }
}

/// Silence is a claim about the speaker, so it holds only when every Provider
/// that ran answered: a failed one might have heard what the other missed. A
/// Deepgram the user turned off has no say. Everything the silence error knew
/// is already in the Recording's evidence.
fn silence_needs_every_provider(
    error: BoundaryError,
    provider_failures: &[ProviderFailure],
    deepgram_enabled: bool,
) -> BoundaryError {
    let a_provider_failed = provider_failures
        .iter()
        .any(|failure| failure.provider != Provider::Deepgram || deepgram_enabled);
    if error.kind() == BoundaryKind::SilentRecording && a_provider_failed {
        return BoundaryError::new(BoundaryKind::Provider, error.diagnostic());
    }
    error
}

/// Enforces the no-silent-absence invariant: every configured provider must end
/// a Recording with either a Source Transcript or a failure entry. Any provider
/// with neither (torn down by a capture abort or a shutdown mid-start — its
/// stream HAD started) is recorded as Aborted with the cause. Start-sequence
/// failures do their own accounting, because a provider never reached there is
/// NotStarted, not Aborted.
/// Collapses whatever failure the pipeline recorded for a disabled Deepgram
/// Provider into the single canonical NotStarted entry. Disabled Deepgram never
/// produces a Source Transcript, so replacing its entry can never hide a real
/// result; it only normalizes bookkeeping the completion/abort accounting
/// emitted while unaware the Provider was intentionally skipped. Sorted by
/// Provider to match the coordinator's ordering convention.
fn normalize_disabled_deepgram(provider_failures: &mut Vec<ProviderFailure>) {
    provider_failures.retain(|failure| failure.provider != Provider::Deepgram);
    provider_failures.push(ProviderFailure::new(
        Provider::Deepgram,
        ProviderFailureStage::NotStarted,
        DEEPGRAM_DISABLED_DIAGNOSTIC,
    ));
    provider_failures.sort_by_key(|failure| failure.provider);
}

fn account_for_missing_providers(
    source_records: &[SourceTranscriptRecord],
    provider_failures: &mut Vec<ProviderFailure>,
    diagnostic: &str,
) {
    for provider in [Provider::Deepgram, Provider::Groq] {
        let has_source = source_records
            .iter()
            .any(|source| source.provider == provider);
        let has_failure = provider_failures
            .iter()
            .any(|failure| failure.provider == provider);
        if !has_source && !has_failure {
            provider_failures.push(ProviderFailure::new(
                provider,
                ProviderFailureStage::Aborted,
                diagnostic.to_owned(),
            ));
        }
    }
}

/// Builds the persisted diagnostic record for one completed Recording from its
/// lifecycle evidence and the collected transcripts. The public error message
/// (never the internal diagnostic) is recorded so history never leaks a secret.
fn diagnostic_record(
    evidence: &LifecycleEvidence,
    source_transcripts: Vec<SourceTranscriptRecord>,
    provider_failures: Vec<ProviderFailure>,
    final_transcript: Option<String>,
    debug_audio: Option<voisu_core::DebugAudioRecord>,
    smart_writing: Option<SmartWritingDiagnostic>,
    dpr: Option<DprDiagnostic>,
    error: Option<&BoundaryError>,
    local_asr: Option<voisu_core::LocalAsrDiagnostic>,
) -> DiagnosticRecord {
    let mut record = DiagnosticRecord::new(evidence.correlation_id.clone(), evidence.recording_id);
    record.stages = evidence.stages.clone();
    record.streamed_chunk_count = evidence.streamed_chunk_count;
    record.source_transcripts = source_transcripts;
    if let Some(selection) = evidence.source_selection_diagnostic.as_ref() {
        record.source_coverage = selection.sources.clone();
        record.selected_provider = selection.selected_provider;
        record.selection_confidence = selection.confidence;
    }
    record.provider_failures = provider_failures;
    if let Some(text) = final_transcript {
        record.set_final_transcript(text);
    }
    record.selection = evidence.transcript_selection;
    record.validation_reason = evidence.validation_reason.clone();
    record.fallback_reason = evidence.fallback_reason.clone();
    record.reconciliation_requested = evidence.reconciliation_requested;
    record.recovery_attempted = evidence.recovery_attempted;
    record.delivery_count = evidence.delivery_count;
    record.delivery_method = evidence.delivery_method;
    record.delivery_fallback_reason = evidence.delivery_fallback_reason.clone();
    record.first_chunk_ms = evidence.first_chunk_ms;
    record.capture_finalized_ms = evidence.capture_finalized_ms;
    record.truncated_by = evidence.truncated_by;
    record.provider_timings_ms = evidence.provider_timings_ms.clone();
    record.release_to_text_ms = evidence.release_to_text_ms;
    record.recording_duration_ms = evidence.recording_duration_ms;
    record.stop_to_finalized_ms = evidence.stop_to_finalized_ms;
    record.stop_to_delivered_ms = evidence.stop_to_delivered_ms;
    record.error = error.map(|error| error.public_message().to_owned());
    record.debug_audio = debug_audio;
    record.smart_writing = smart_writing;
    record.dpr = dpr;
    record.intent_reconstruction = evidence.intent_reconstruction.clone();
    record.confidence_arbitration = evidence.confidence_arbitration.clone();
    record.local_asr = local_asr;
    record
}

/// The adapters and response a finished replay hands back through its
/// supervisor. Adapters travel inside the task's return value, so the ONLY way
/// they can be lost is a panic — which the supervisor detects and repairs.
struct ReplayResult {
    deepgram: Box<dyn TranscriptProvider>,
    groq: Box<dyn TranscriptProvider>,
    validator: Box<dyn TranscriptValidator>,
    response: Response,
}

/// Awaits the supervised replay task and reports completion to the actor on
/// EVERY path. If the replay panicked, the borrowed adapters were dropped with
/// it, so the supervisor rebuilds fresh ones (the adapters are stateless
/// constructors) and completes with an error — the daemon must never wedge in
/// Replaying.
async fn supervise_replay(
    replay: JoinHandle<ReplayResult>,
    id: u64,
    controlled: bool,
    deepgram_enabled: bool,
    keyterms: Arc<Vec<String>>,
    whisper_prompt: Arc<String>,
    language: Arc<String>,
    reply: oneshot::Sender<Response>,
    actor: mpsc::Sender<ActorMessage>,
    reaper: ProviderReaper,
) {
    let completion = match replay.await {
        Ok(result) => ReplayCompletion {
            id,
            deepgram: result.deepgram,
            groq: result.groq,
            validator: result.validator,
            reply,
            response: result.response,
        },
        Err(join_error) => {
            log_best_effort(format_args!(
                "Replay {id}: replay task failed: {join_error}"
            ));
            let (deepgram, groq, validator) = rebuild_replay_adapters(
                controlled,
                deepgram_enabled,
                &keyterms,
                whisper_prompt.as_ref(),
                &language,
                &reaper,
            );
            ReplayCompletion {
                id,
                deepgram,
                groq,
                validator,
                reply,
                response: Response::rejected(Some(DaemonState::Idle), "fixture replay failed"),
            }
        }
    };
    // A replay whose capture/provider abort timed out dropped its adapters
    // above, adopting their cleanup into the reaper. Drain to completion before
    // acknowledging: ReplayCompleted alone permits the Idle transition, so the
    // next Recording cannot overlap this replay's blocking cleanup.
    reaper.drain_to_completion(RECOVERY_ABORT_DEADLINE).await;
    let _ = actor
        .send(ActorMessage::ReplayCompleted(Box::new(completion)))
        .await;
}

/// Rebuilds the provider and validation adapters after a replay panic dropped
/// the originals. Mirrors the actor's startup construction. `language` is the
/// replay's already-resolved language snapshot, so the tail needs no
/// environment read and can emit no stray stderr.
fn rebuild_replay_adapters(
    controlled: bool,
    deepgram_enabled: bool,
    keyterms: &[String],
    whisper_prompt: &str,
    language: &str,
    reaper: &ProviderReaper,
) -> (
    Box<dyn TranscriptProvider>,
    Box<dyn TranscriptProvider>,
    Box<dyn TranscriptValidator>,
) {
    // Use the daemon-start toggle and captured provider snapshots, never a
    // fresh config or dictionary read: this runs inside the supervised replay
    // tail, which must stay panic-free and free of filesystem I/O and stray
    // stderr. A live `voisu deepgram` toggle still takes effect only after the
    // documented daemon restart.
    if !deepgram_enabled && keyterms.is_empty() && whisper_prompt.is_empty() && language.is_empty()
    {
        let (deepgram, groq) = local_routing::cloud_free_slots();
        return (
            deepgram,
            groq,
            Box::new(MergeResultValidator::new(reaper.clone())),
        );
    }
    let deepgram =
        build_deepgram_provider(deepgram_enabled, controlled, keyterms, language, reaper);
    if controlled {
        (
            deepgram,
            Box::new(ControlledProvider::from_env(Provider::Groq)),
            Box::new(ControlledValidator::from_env(
                voisu_app::config::intent_reconstruction_enabled(),
            )),
        )
    } else {
        (
            deepgram,
            build_groq_provider(
                false,
                whisper_prompt.to_owned(),
                language.to_owned(),
                reaper,
            ),
            if voisu_app::config::intent_reconstruction_enabled() {
                Box::new(MergeResultValidator::intent_reconstruction(reaper.clone()))
            } else {
                Box::new(MergeResultValidator::new(reaper.clone()))
            },
        )
    }
}

/// Replays a fixed captured fixture named `fixture_name` — which must live
/// inside the approved private fixture directory — through the provider and
/// validation boundaries without capturing audio, then returns the borrowed
/// adapters through its supervisor so the daemon is reusable. The fixture is
/// raw s16le/mono/16 kHz PCM, the same format capture produces.
async fn replay_recording(
    fixture_name: String,
    id: u64,
    fixture_dir: PathBuf,
    mut deepgram: Box<dyn TranscriptProvider>,
    mut groq: Box<dyn TranscriptProvider>,
    mut validator: Box<dyn TranscriptValidator>,
    provider_deadline: Duration,
    deepgram_enabled: bool,
) -> ReplayResult {
    let response = match run_replay(
        &fixture_name,
        &fixture_dir,
        id,
        &mut deepgram,
        &mut groq,
        validator.as_mut(),
        provider_deadline,
        deepgram_enabled,
    )
    .await
    {
        Ok(outcome) => {
            let mut evidence = base_evidence(
                id,
                voisu_core::correlation_id(id),
                vec![
                    LifecycleStage::ProvidersCompleted,
                    LifecycleStage::ValidationCompleted,
                ],
            );
            evidence.source_transcript_providers = outcome
                .source_transcripts
                .iter()
                .map(|source| source.provider)
                .collect();
            evidence.provider_timings_ms = outcome.timings_ms;
            evidence.provider_failures = outcome.provider_failures;
            evidence.transcript_selection = Some(outcome.decision.selection);
            if let Some(attempt) = &outcome.decision.intent_reconstruction {
                evidence.intent_reconstruction = Some(IntentReconstructionDiagnostic {
                    model: voisu_app::system::DEFAULT_GROQ_RECONCILIATION_MODEL.to_owned(),
                    eligibility: attempt.eligibility,
                    outcome: attempt.outcome,
                    elapsed_ms: outcome.reconstruction_elapsed_ms,
                    candidate: attempt.candidate.clone(),
                });
            }
            evidence.validation_reason = Some(outcome.decision.validation_reason.clone());
            evidence.fallback_reason = outcome.decision.fallback_reason.clone();
            evidence.reconciliation_requested = outcome.decision.reconciliation_requested;
            evidence.recovery_attempted = outcome.decision.recovery_attempted;
            evidence.confidence_arbitration = outcome.decision.confidence_arbitration.clone();
            // Machine-readable replay evidence: the provider-tagged Source
            // Transcript texts and the final selected Transcript, clamped to
            // the same per-text budget as history so the response stays
            // bounded. Local-only, like every replay output.
            evidence.source_transcripts = outcome
                .source_transcripts
                .iter()
                .map(SourceTranscriptRecord::new)
                .collect();
            evidence.final_transcript = Some(clamp_stored_transcript_text(
                outcome.decision.transcript.0.clone(),
            ));
            Response::with_evidence(
                true,
                Some(DaemonState::Idle),
                format!(
                    "replayed fixture through {} Source Transcript(s)",
                    outcome.source_transcripts.len()
                ),
                Some(evidence),
            )
        }
        Err(error) => {
            eprintln!("Replay {id}: {}", error.diagnostic());
            Response::rejected(Some(DaemonState::Idle), error.public_message())
        }
    };
    ReplayResult {
        deepgram,
        groq,
        validator,
        response,
    }
}

/// What one admitted file piece runs on, by Engine.
enum FilePieceWork {
    Cloud {
        deepgram: Box<dyn TranscriptProvider>,
        groq: Box<dyn TranscriptProvider>,
        validator: Box<dyn TranscriptValidator>,
    },
    Local {
        worker: Box<local_routing::FilePiece>,
        user_terms: Vec<String>,
    },
}

/// Runs on the admission queue. Refuses a piece whose Engine is not the one
/// the user was told about, then takes the adapters or the worker.
fn admit_file_piece(
    admitted: Result<AsrMode, Box<Response>>,
    engine: AsrMode,
    controlled: bool,
    deepgram_enabled: bool,
    reaper: &ProviderReaper,
) -> Result<FilePieceWork, String> {
    let mode = admitted.map_err(|response| response.message)?;
    let unstarted = local_routing::UnstartedAdmission::claim(mode == AsrMode::Local);
    if mode != engine {
        return Err(format!(
            "the engine is now {}; run the command again to use it",
            asr_mode::engine_name(mode)
        ));
    }
    let snapshot = voisu_app::dictionary::dictionary_snapshot();
    if mode == AsrMode::Local {
        unstarted.hand_off();
        return Ok(FilePieceWork::Local {
            worker: Box::new(local_routing::FilePiece::begin()),
            user_terms: snapshot.user_terms,
        });
    }
    let (deepgram, groq, _) = rebuild_replay_adapters(
        controlled,
        // `voisu file` announces the providers from the config as it is now. A
        // Deepgram turned off since this daemon started must not get the audio.
        deepgram_enabled && voisu_app::config::deepgram_enabled(),
        &voisu_app::dictionary::deepgram_keyterms(&snapshot.merged),
        &voisu_app::dictionary::whisper_prompt_for_terms(&snapshot.merged),
        &voisu_app::config::transcription_language(),
        reaper,
    );
    // A file's text stays as spoken whatever the Writing setting, so never
    // with Intent Reconstruction, which may reword it.
    let mut validator: Box<dyn TranscriptValidator> = if controlled {
        Box::new(ControlledValidator::from_env(false))
    } else {
        Box::new(MergeResultValidator::new(reaper.clone()))
    };
    validator.set_user_vocabulary(snapshot.user_terms);
    validator.set_dictionary_terms(snapshot.merged);
    Ok(FilePieceWork::Cloud {
        deepgram,
        groq,
        validator,
    })
}

async fn transcribe_file_piece(
    work: FilePieceWork,
    id: u64,
    pcm: Vec<u8>,
    deepgram_enabled: bool,
    reaper: &ProviderReaper,
) -> Result<FilePieceOutcome, String> {
    match work {
        FilePieceWork::Cloud {
            mut deepgram,
            mut groq,
            mut validator,
        } => {
            let result = replay_pcm(
                pcm,
                id,
                &mut deepgram,
                &mut groq,
                validator.as_mut(),
                PROVIDER_DEADLINE,
                deepgram_enabled,
            )
            .await;
            drop((deepgram, groq, validator));
            reaper.drain_to_completion(RECOVERY_ABORT_DEADLINE).await;
            match result {
                Ok(outcome) => Ok(FilePieceOutcome::Text(outcome.decision.transcript.0)),
                Err(error)
                    if matches!(
                        error.kind(),
                        BoundaryKind::SilentRecording
                            | BoundaryKind::EmptyRecording
                            | BoundaryKind::TooShortRecording
                    ) =>
                {
                    Ok(FilePieceOutcome::NoSpeech)
                }
                Err(error) => {
                    eprintln!("File piece {id}: {}", error.diagnostic());
                    Err(error.public_message().to_owned())
                }
            }
        }
        FilePieceWork::Local { worker, user_terms } => {
            // Inference blocks for seconds; keep it off the async runtime.
            let (done_tx, done_rx) = oneshot::channel();
            std::thread::Builder::new()
                .name("file-piece".to_owned())
                .spawn(move || {
                    let piece_id = voisu_core::correlation_id(id);
                    let _ = done_tx.send(worker.transcribe(&piece_id, pcm, &user_terms));
                })
                .map_err(|error| format!("cannot start transcription: {error}"))?;
            match done_rx.await {
                Ok(outcome) => outcome.map_err(|error| error.message()),
                Err(_) => Err("transcription stopped unexpectedly".to_owned()),
            }
        }
    }
}

fn file_piece_response(state: DaemonState, outcome: Result<FilePieceOutcome, String>) -> Response {
    match outcome {
        Ok(outcome) => {
            let mut response = Response::success(state, "file piece");
            response.file_piece = Some(outcome);
            response
        }
        Err(message) => Response::rejected(Some(state), message),
    }
}

const MAX_FIXTURE_BYTES: u64 = 32 * 1024 * 1024;

/// Opens and reads a replay fixture with no TOCTOU window: the name must be a
/// plain component inside the approved fixture directory, the open itself
/// refuses symlinks (O_NOFOLLOW) and never blocks on a FIFO (O_NONBLOCK), and
/// every property — regular file, owner, size — is validated on the OPENED
/// descriptor before a bounded read from that same descriptor. Nothing outside
/// the fixture directory can ever be sent to a provider.
fn read_fixture(fixture_dir: &Path, name: &str) -> Result<Vec<u8>, BoundaryError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(BoundaryError::new(
            BoundaryKind::Capture,
            "fixture must be a plain file name inside the fixture directory",
        ));
    }
    let path = fixture_dir.join(name);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|error| {
            BoundaryError::new(
                BoundaryKind::Capture,
                format!("cannot open fixture: {error}"),
            )
        })?;
    let metadata = file.metadata().map_err(|error| {
        BoundaryError::new(
            BoundaryKind::Capture,
            format!("cannot inspect fixture: {error}"),
        )
    })?;
    if !metadata.is_file() {
        return Err(BoundaryError::new(
            BoundaryKind::Capture,
            "fixture must be a regular file",
        ));
    }
    // SAFETY: geteuid has no preconditions and does not mutate memory.
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(BoundaryError::new(
            BoundaryKind::Capture,
            "fixture must be owned by the current user",
        ));
    }
    if metadata.len() > MAX_FIXTURE_BYTES {
        return Err(BoundaryError::new(
            BoundaryKind::Capture,
            "fixture is too large",
        ));
    }
    let mut bytes = Vec::new();
    std::io::Read::take(file, MAX_FIXTURE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            BoundaryError::new(
                BoundaryKind::Capture,
                format!("cannot read fixture: {error}"),
            )
        })?;
    if bytes.len() as u64 > MAX_FIXTURE_BYTES {
        return Err(BoundaryError::new(
            BoundaryKind::Capture,
            "fixture is too large",
        ));
    }
    if bytes.is_empty() {
        return Err(BoundaryError::new(
            BoundaryKind::EmptyRecording,
            "fixture is empty",
        ));
    }
    Ok(bytes)
}

async fn run_replay(
    fixture_name: &str,
    fixture_dir: &Path,
    id: u64,
    deepgram: &mut Box<dyn TranscriptProvider>,
    groq: &mut Box<dyn TranscriptProvider>,
    validator: &mut dyn TranscriptValidator,
    provider_deadline: Duration,
    deepgram_enabled: bool,
) -> Result<ReplayOutcome, BoundaryError> {
    let bytes = read_fixture(fixture_dir, fixture_name)?;
    replay_pcm(
        bytes,
        id,
        deepgram,
        groq,
        validator,
        provider_deadline,
        deepgram_enabled,
    )
    .await
}

/// Runs audio that already exists through both Providers and validation.
async fn replay_pcm(
    bytes: Vec<u8>,
    id: u64,
    deepgram: &mut Box<dyn TranscriptProvider>,
    groq: &mut Box<dyn TranscriptProvider>,
    validator: &mut dyn TranscriptValidator,
    provider_deadline: Duration,
    deepgram_enabled: bool,
) -> Result<ReplayOutcome, BoundaryError> {
    let deepgram_stream = deepgram.start(id)?;
    let groq_stream = match groq.start(id) {
        Ok(stream) => stream,
        Err(error) => {
            // A partial start must not detach the already-started stream: abort
            // it and await the abort under the bounded recovery deadline before
            // the failure becomes observable — the same ownership discipline as
            // the dictation start path.
            match timeout(RECOVERY_ABORT_DEADLINE, deepgram_stream.abort()).await {
                Ok(Ok(())) => {}
                Ok(Err(abort_error)) => eprintln!(
                    "Replay {id}: provider abort failed: {}",
                    abort_error.diagnostic()
                ),
                Err(_) => eprintln!("Replay {id}: provider abort timed out"),
            }
            return Err(error);
        }
    };
    let coordinator = ProviderCoordinator::start(
        provider_deadline,
        RECOVERY_ABORT_DEADLINE,
        ProviderStreams {
            deepgram: deepgram_stream,
            groq: groq_stream,
        },
    );
    let mut outcome = replay_capture(CapturedAudio::new(bytes), coordinator, validator).await?;
    if !deepgram_enabled {
        normalize_disabled_deepgram(&mut outcome.provider_failures);
    }
    Ok(outcome)
}

/// Upper bound the listener waits for the actor's reply to one Toggle before
/// it gives up on that activation and reads the next. It comfortably exceeds a
/// full stop-and-process cycle; exceeding it means the actor is wedged, and the
/// listener logs and moves on rather than blocking future activations forever.
const SHORTCUT_TOGGLE_REPLY_DEADLINE: Duration = Duration::from_secs(60);

/// Production bounds for the self-healing rebind backoff: quick first retries,
/// then capped, retried indefinitely. The daemon is long-lived, so a portal
/// that is not yet ready at login or an activation stream dropped by
/// suspend/resume is temporary — Voisu keeps trying until the desktop portal is
/// reachable and the Trigger Key binds on its own, with no manual restart.
const SHORTCUT_REBIND_INITIAL: Duration = Duration::from_secs(1);
const SHORTCUT_REBIND_MAX: Duration = Duration::from_secs(30);

/// Bounded, indefinitely-retrying backoff between attempts to re-establish the
/// Trigger Key binding. Test builds shrink the interval through
/// `VOISU_TEST_SHORTCUT_REBIND_INITIAL_MS` / `VOISU_TEST_SHORTCUT_REBIND_MAX_MS`
/// so the suite never waits on real seconds.
struct RebindBackoff {
    initial: Duration,
    max: Duration,
    current: Duration,
}

impl RebindBackoff {
    fn from_env() -> Self {
        // A one-millisecond floor keeps the interval from collapsing to a busy
        // loop even if a test sets it to zero.
        let initial = env_millis_or(
            "VOISU_TEST_SHORTCUT_REBIND_INITIAL_MS",
            SHORTCUT_REBIND_INITIAL,
        )
        .max(Duration::from_millis(1));
        let max =
            env_millis_or("VOISU_TEST_SHORTCUT_REBIND_MAX_MS", SHORTCUT_REBIND_MAX).max(initial);
        Self {
            initial,
            max,
            current: initial,
        }
    }

    /// A fresh, healthy binding restarts the backoff from its initial interval.
    fn reset(&mut self) {
        self.current = self.initial;
    }

    /// Sleeps the current interval, then grows it toward `max`. Returns `true`
    /// if the daemon is shutting down — the actor dropped its receiver — so a
    /// sleeping backoff never delays teardown and the listener exits at once
    /// instead of finishing the nap.
    async fn wait_or_shutdown(&mut self, actor: &mpsc::Sender<ActorMessage>) -> bool {
        let nap = self.current;
        // Saturating so an absurd (but valid) test interval can never overflow
        // the doubling into a Duration panic, which would kill this detached
        // task and leave the Trigger Key dead while the daemon lives on.
        self.current = self.current.saturating_mul(2).min(self.max);
        tokio::select! {
            _ = tokio::time::sleep(nap) => false,
            _ = actor.closed() => true,
        }
    }
}

/// Binds the Trigger Key through the Global Shortcuts portal and turns each
/// activation into a Toggle. The binding is self-healing: an unavailable or
/// unresponsive portal at login, or an activation stream dropped by
/// suspend/resume, clears the displayed binding and retries with bounded
/// backoff until the portal is reachable and the Trigger Key rebinds on its own
/// — no manual restart. A portal that leaves the bus (crash/restart) clears the
/// binding immediately and rebinds once a new portal owns the name. A
/// `Session.Closed` is likewise treated as recoverable — the XDG protocol gives
/// it no reason, so a benign compositor/backend reset must not kill the binding.
/// Only one truly permanent decision retires the listener for good: a refused
/// bind (portal response 1, an explicit user cancellation), which stops all
/// further prompting. A genuine revocation is expected to surface as exactly
/// that refusal on the rebind after the closure — but the bound is the
/// portal's to enforce, not this listener's: if the portal neither accepts nor
/// refuses the rebind (a timeout, a response-2 hiccup), bounded-backoff
/// re-attempts continue, because retiring on an unanswered rebind would
/// permanently kill the Trigger Key on the benign resets this loop exists to
/// survive. Throughout, CLI start/stop/toggle stay fully usable and
/// `voisu shortcut` never shows a stale binding. Tests substitute the portal
/// edge by pointing
/// `DBUS_SESSION_BUS_ADDRESS` at a private bus running a controlled portal
/// service — the daemon itself always runs this production listener.
async fn shortcut_listener(actor: mpsc::Sender<ActorMessage>) {
    let mut portal: Box<dyn ShortcutPortal> = Box::new(FedoraShortcutPortal::new());
    let mut backoff = RebindBackoff::from_env();
    // Whether the daemon has already announced that the Trigger Key is down, so
    // the retry loop logs the first failure and the eventual recovery — never
    // one line per attempt.
    let mut announced_down = false;
    'rebind: loop {
        let mut session = match portal.bind().await {
            Ok(session) => session,
            Err(error) if error.is_permanent() => {
                // The desktop or user refused the Trigger Key. Retrying would
                // reprompt an already-made decision, so retire quietly like an
                // explicit revocation; start, stop, and toggle stay available.
                eprintln!(
                    "Couldn't set up your Trigger Key: {}; voisu start, stop, and toggle still work",
                    error.diagnostic()
                );
                let _ = actor.send(ActorMessage::ShortcutBound(None)).await;
                return;
            }
            Err(error) => {
                if !announced_down {
                    eprintln!(
                        "Couldn't set up your Trigger Key: {}; trying again until the desktop is ready",
                        error.diagnostic()
                    );
                    announced_down = true;
                }
                // Keep the displayed binding truthful while the portal is down.
                let _ = actor.send(ActorMessage::ShortcutBound(None)).await;
                if backoff.wait_or_shutdown(&actor).await {
                    return;
                }
                continue 'rebind;
            }
        };
        if announced_down {
            eprintln!("Trigger Key bound");
            announced_down = false;
        }
        backoff.reset();
        if actor
            .send(ActorMessage::ShortcutBound(Some(session.binding())))
            .await
            .is_err()
        {
            return;
        }
        loop {
            match session.next_event().await {
                Ok(voisu_core::ShortcutEvent::Activated) => {
                    let (reply_tx, reply_rx) = oneshot::channel();
                    if actor
                        .send(ActorMessage::Command(Command::Toggle, reply_tx))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    // Await the reply before reading the next activation: the
                    // actor already rejects overlapping Toggles, and processing
                    // them one at a time gives a natural debounce so a burst of
                    // activations cannot spawn overlapping Recordings or
                    // duplicate stop processing.
                    match timeout(SHORTCUT_TOGGLE_REPLY_DEADLINE, reply_rx).await {
                        Ok(Ok(response)) => {
                            eprintln!("Trigger Key activation: {}", response.message);
                        }
                        Ok(Err(_)) => return,
                        Err(_) => {
                            eprintln!("Trigger Key activation timed out awaiting the daemon");
                        }
                    }
                }
                Ok(voisu_core::ShortcutEvent::SessionClosed) => {
                    eprintln!("Trigger Key session closed; rebinding the Trigger Key");
                    // A closed session is recoverable: clear the displayed
                    // binding and rebind with backoff. A genuine revocation is
                    // expected to answer that rebind with a refusal (response
                    // 1), which is what retires the listener; if the portal
                    // neither accepts nor refuses, re-attempts continue on
                    // backoff — the closure alone never retires the Trigger
                    // Key, or a benign reset would kill it for good.
                    let _ = actor.send(ActorMessage::ShortcutBound(None)).await;
                    announced_down = true;
                    if backoff.wait_or_shutdown(&actor).await {
                        return;
                    }
                    continue 'rebind;
                }
                Ok(voisu_core::ShortcutEvent::PortalLost) => {
                    eprintln!("Trigger Key portal left the bus; binding cleared until it returns");
                    let _ = actor.send(ActorMessage::ShortcutBound(None)).await;
                    // Keep polling the SAME session: its portal owner watch
                    // stays live and yields PortalRestarted on a new owner.
                }
                Ok(voisu_core::ShortcutEvent::PortalRestarted) => {
                    eprintln!("Trigger Key portal restarted; rebinding the Trigger Key");
                    // The old binding is stale on the new portal either way.
                    let _ = actor.send(ActorMessage::ShortcutBound(None)).await;
                    continue 'rebind;
                }
                Err(error) => {
                    eprintln!(
                        "Trigger Key activation stream failed: {}; rebinding the Trigger Key",
                        error.diagnostic()
                    );
                    let _ = actor.send(ActorMessage::ShortcutBound(None)).await;
                    // A dropped stream (e.g. after suspend/resume) is transient:
                    // clear the binding and rebind with backoff instead of
                    // retiring the listener. Mark the binding down so a bind
                    // failure during recovery stays quiet and the eventual
                    // success logs "Trigger Key bound".
                    announced_down = true;
                    if backoff.wait_or_shutdown(&actor).await {
                        return;
                    }
                    continue 'rebind;
                }
            }
        }
    }
}

async fn serve(
    stream: UnixStream,
    actor: mpsc::Sender<ActorMessage>,
    levels: LevelRegistry,
) -> Result<(), String> {
    let (reader, mut writer) = stream.into_split();
    let mut request = String::new();
    let mut limited = BufReader::new(reader).take(MAX_FRAME_BYTES + 1);
    timeout(IO_DEADLINE, limited.read_line(&mut request))
        .await
        .map_err(|_| "CLI read deadline elapsed".to_owned())?
        .map_err(|error| format!("cannot read CLI command: {error}"))?;
    if request.len() as u64 > MAX_FRAME_BYTES || !request.ends_with('\n') {
        return Err("CLI command frame is too large or incomplete".to_owned());
    }
    let envelope: VersionEnvelope = serde_json::from_str(&request)
        .map_err(|error| format!("cannot decode protocol envelope: {error}"))?;
    let (response, write_deadline, paged) = if envelope.version != PROTOCOL_VERSION {
        (
            Response::rejected(
                None,
                format!(
                    "unsupported protocol version {}; expected {PROTOCOL_VERSION}",
                    envelope.version
                ),
            ),
            IO_DEADLINE,
            false,
        )
    } else {
        let request: Request = serde_json::from_str(&request)
            .map_err(|error| format!("cannot decode CLI command: {error}"))?;
        let write_deadline = command_write_deadline(&request.command);
        let paged = request.paged;
        let response = match request.command {
            Command::Level { after_seq } => Response::with_level_frames(levels.after(after_seq)),
            Command::TranscribePiece { engine, pcm_bytes } => {
                if pcm_bytes == 0 || pcm_bytes % 2 != 0 || pcm_bytes > MAX_FILE_PIECE_BYTES {
                    return Err("file piece has an invalid size".to_owned());
                }
                let mut pcm = vec![0; pcm_bytes];
                limited.set_limit(pcm_bytes as u64);
                timeout(IO_DEADLINE, limited.read_exact(&mut pcm))
                    .await
                    .map_err(|_| "file piece read deadline elapsed".to_owned())?
                    .map_err(|error| format!("cannot read file piece: {error}"))?;
                let (reply, reply_rx) = oneshot::channel();
                actor
                    .send(ActorMessage::TranscribePiece { engine, pcm, reply })
                    .await
                    .map_err(|_| "lifecycle actor is unavailable".to_owned())?;
                reply_rx
                    .await
                    .map_err(|_| "file piece was cancelled".to_owned())?
            }
            command => {
                let (reply_tx, reply_rx) = oneshot::channel();
                actor
                    .send(ActorMessage::Command(command, reply_tx))
                    .await
                    .map_err(|_| "lifecycle actor is unavailable".to_owned())?;
                reply_rx
                    .await
                    .map_err(|_| "lifecycle actor dropped its response".to_owned())?
            }
        };
        (response, write_deadline, paged)
    };
    write_response(&mut writer, response, write_deadline, paged).await
}

async fn write_response(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    mut response: Response,
    write_deadline: Duration,
    paged: bool,
) -> Result<(), String> {
    let write_started = Instant::now();
    // A client that did not ask for paging cannot reassemble pages. Keep its
    // history inline, newest first, but trim the oldest tail until the complete
    // frame fits the one-mebibyte ceiling enforced by the shipped legacy CLI.
    // A useful recent snapshot is backward compatible; a frame the client must
    // reject is not.
    if !paged {
        bound_legacy_history(&mut response)?;
        return write_response_frame(writer, &response, write_started, write_deadline).await;
    }
    let diagnostic = if let Some(history) = response.history.take() {
        Some(
            serde_json::to_string(&history)
                .map_err(|error| format!("cannot encode diagnostic history: {error}"))?,
        )
    } else if let Some(export) = response.export.take() {
        Some(
            serde_json::to_string(&export)
                .map_err(|error| format!("cannot encode diagnostic export: {error}"))?,
        )
    } else {
        None
    };

    let Some(payload) = diagnostic else {
        return write_response_frame(writer, &response, write_started, write_deadline).await;
    };

    let mut start = 0;
    let mut sequence = 0;
    while start < payload.len() {
        let mut end = (start + DIAGNOSTIC_PAGE_BYTES).min(payload.len());
        while !payload.is_char_boundary(end) {
            end -= 1;
        }
        response.diagnostic_page = Some(DiagnosticPage {
            sequence,
            last: end == payload.len(),
            payload: payload[start..end].to_owned(),
        });
        write_response_frame(writer, &response, write_started, write_deadline).await?;
        start = end;
        sequence += 1;
    }
    Ok(())
}

fn bound_legacy_history(response: &mut Response) -> Result<(), String> {
    let Some(records) = response.history.take() else {
        return Ok(());
    };
    let mut fits = 0;
    let mut too_many = records.len() + 1;
    while fits + 1 < too_many {
        let candidate = fits + (too_many - fits) / 2;
        response.history = Some(records[..candidate].to_vec());
        let frame_bytes = serde_json::to_vec(response)
            .map_err(|error| format!("cannot encode daemon response: {error}"))?
            .len()
            + 1;
        if frame_bytes <= LEGACY_MAX_RESPONSE_BYTES {
            fits = candidate;
        } else {
            too_many = candidate;
        }
    }
    // Zero records fit while records exist: the NEWEST record alone overflows
    // the legacy ceiling. Records are not globally size-bounded, so this is
    // reachable. Sending the empty prefix would present a successful, genuinely
    // empty durable history to a client whose history is not empty — the exact
    // silent data-loss presentation this daemon must never produce. Tell the
    // client instead; the message is a fixed literal, so the rejection always
    // fits the frame it is replacing.
    if fits == 0 && !records.is_empty() {
        response.ok = false;
        response.history = None;
        response.message = "the newest diagnostic record is too large for an unpaged client; \
                            upgrade voisu to read this history in pages"
            .to_owned();
        return Ok(());
    }
    response.history = Some(records.into_iter().take(fits).collect());
    Ok(())
}

fn command_write_deadline(command: &Command) -> Duration {
    match command {
        Command::History | Command::Export(_) => DIAGNOSTIC_RESPONSE_DEADLINE,
        _ => IO_DEADLINE,
    }
}

async fn write_response_frame(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    response: &Response,
    write_started: Instant,
    write_deadline: Duration,
) -> Result<(), String> {
    let mut encoded = serde_json::to_vec(response)
        .map_err(|error| format!("cannot encode daemon response: {error}"))?;
    encoded.push(b'\n');
    let remaining = write_deadline
        .checked_sub(write_started.elapsed())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| "CLI write deadline elapsed".to_owned())?;
    timeout(remaining, writer.write_all(&encoded))
        .await
        .map_err(|_| "CLI write deadline elapsed".to_owned())?
        .map_err(|error| format!("cannot write daemon response: {error}"))
}

struct ControlledCapture {
    fail_begin_once: bool,
    panic_next_chunk_once: bool,
    finish_failures_remaining: u32,
    recording_outcome_once: Option<String>,
    fail_abort: bool,
    abort_stall: Duration,
    chunks: u32,
    chunk_delay: Duration,
    deadline_after_chunks: Option<u32>,
    buffer_cap_after_chunks: Option<u32>,
    /// Deterministic paused Level producer: this many frames, with lead band
    /// values 10, 20, 30, ..., are pushed once during `begin` — before the
    /// CLI's start reply — and never again, so Level IPC tests observe a
    /// stable, ordered frame set with no live-writer race.
    level_frames: u32,
    levels: LevelRegistry,
}

fn env_millis(name: &str) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or_default()
}

fn env_millis_or(name: &str, default: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(default)
}

impl ControlledCapture {
    fn from_env(levels: LevelRegistry) -> Self {
        let chunks = std::env::var("VOISU_TEST_CAPTURE_CHUNKS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let chunk_delay = env_millis("VOISU_TEST_CHUNK_DELAY_MS");
        Self {
            fail_begin_once: std::env::var_os("VOISU_TEST_CAPTURE_BEGIN_FAILURE").is_some(),
            panic_next_chunk_once: std::env::var_os("VOISU_TEST_CAPTURE_PUMP_PANIC").is_some(),
            finish_failures_remaining: std::env::var("VOISU_TEST_CAPTURE_FINISH_FAILURES")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or_else(|| {
                    u32::from(std::env::var_os("VOISU_TEST_CAPTURE_FINISH_FAILURE").is_some())
                }),
            recording_outcome_once: std::env::var("VOISU_TEST_RECORDING_OUTCOME").ok(),
            fail_abort: std::env::var_os("VOISU_TEST_CAPTURE_ABORT_FAILURE").is_some(),
            abort_stall: env_millis("VOISU_TEST_CAPTURE_ABORT_STALL_MS"),
            chunks,
            chunk_delay,
            deadline_after_chunks: std::env::var("VOISU_TEST_DEADLINE_AFTER_CHUNKS")
                .ok()
                .and_then(|value| value.parse().ok()),
            buffer_cap_after_chunks: std::env::var("VOISU_TEST_BUFFER_CAP_AFTER_CHUNKS")
                .ok()
                .and_then(|value| value.parse().ok()),
            level_frames: std::env::var("VOISU_TEST_LEVEL_FRAMES")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0),
            levels,
        }
    }
}

impl AudioCapture for ControlledCapture {
    fn begin(&mut self, _recording_id: u64) -> Result<Box<dyn ActiveCapture>, BoundaryError> {
        if std::mem::take(&mut self.fail_begin_once) {
            return Err(BoundaryError::new(
                BoundaryKind::Capture,
                "controlled-capture-begin-detail",
            ));
        }
        if self.level_frames > 0
            && let Some(ring) = self.levels.current()
        {
            for index in 0..self.level_frames {
                ring.push([(index as u8).wrapping_add(1).wrapping_mul(10); 20]);
            }
        }
        let panic_next_chunk = std::mem::take(&mut self.panic_next_chunk_once);
        let fail_finish = self.finish_failures_remaining > 0;
        self.finish_failures_remaining = self.finish_failures_remaining.saturating_sub(1);
        let recording_outcome = self.recording_outcome_once.take();
        Ok(Box::new(ControlledActiveCapture {
            // Stamped here, in begin(), exactly where the real capture stamps
            // its own — so the double exercises the same reporting path.
            deadline_clock: DeadlineClock {
                started: Instant::now(),
                deadline: voisu_app::system::capture_deadline(),
            },
            panic_next_chunk,
            fail_finish,
            recording_outcome,
            fail_abort: self.fail_abort,
            abort_stall: self.abort_stall,
            remaining_chunks: self.chunks,
            chunk_delay: self.chunk_delay,
            deadline_after_chunks: self.deadline_after_chunks,
            buffer_cap_after_chunks: self.buffer_cap_after_chunks,
            chunks_emitted: 0,
            buffer_cap_reached: false,
        }))
    }
}

struct ControlledActiveCapture {
    /// The controlled double counts chunks rather than watching a clock, but it
    /// still owns a real one so the observer path has the same single source of
    /// truth it has in production.
    deadline_clock: DeadlineClock,
    panic_next_chunk: bool,
    fail_finish: bool,
    recording_outcome: Option<String>,
    fail_abort: bool,
    abort_stall: Duration,
    remaining_chunks: u32,
    chunk_delay: Duration,
    deadline_after_chunks: Option<u32>,
    buffer_cap_after_chunks: Option<u32>,
    chunks_emitted: u32,
    buffer_cap_reached: bool,
}

impl ActiveCapture for ControlledActiveCapture {
    fn deadline_clock(&self) -> DeadlineClock {
        self.deadline_clock
    }

    fn next_chunk(&mut self) -> BoundaryFuture<'_, Option<AudioChunk>> {
        Box::pin(async move {
            if std::mem::take(&mut self.panic_next_chunk) {
                panic!("controlled capture pump panic");
            }
            // The Recording Deadline is enforced on the next-chunk poll, exactly
            // like the real PipeWire capture: once the configured number of
            // chunks has streamed, a forgotten Recording stops itself with a
            // RecordingDeadline boundary instead of running forever.
            if let Some(limit) = self.deadline_after_chunks
                && self.chunks_emitted >= limit
            {
                return Err(BoundaryError::new(
                    BoundaryKind::RecordingDeadline,
                    "controlled Recording Deadline elapsed",
                ));
            }
            // The double also honours the clock it hands out through
            // `deadline_clock`. Reporting a Deadline it would not enforce would
            // let controlled tests validate the observer path against a truth
            // the capture never intended to keep. At the default 600 s ceiling
            // this can never fire inside a test, so the chunk-count seam above
            // remains the deterministic one.
            if self.deadline_clock.remaining(Instant::now()).is_zero() {
                return Err(BoundaryError::new(
                    BoundaryKind::RecordingDeadline,
                    "controlled Recording Deadline elapsed",
                ));
            }
            if let Some(limit) = self.buffer_cap_after_chunks
                && self.chunks_emitted >= limit
            {
                self.buffer_cap_reached = true;
                return Ok(None);
            }
            if self.remaining_chunks == 0 {
                // Out of scripted chunks: wait for the clock instead of
                // forever, so a Recording whose reported headroom reaches zero
                // actually stops. Identical to the old unconditional wait
                // whenever the clock still has headroom to give.
                tokio::time::sleep(self.deadline_clock.remaining(Instant::now())).await;
                return Err(BoundaryError::new(
                    BoundaryKind::RecordingDeadline,
                    "controlled Recording Deadline elapsed",
                ));
            }
            self.remaining_chunks -= 1;
            self.chunks_emitted += 1;
            if !self.chunk_delay.is_zero() {
                // The scripted delay races the clock: a capture must not emit
                // audio dated past the Deadline it reports. Identical to a
                // plain sleep whenever the clock still outlasts the delay.
                let headroom = self.deadline_clock.remaining(Instant::now());
                if self.chunk_delay >= headroom {
                    tokio::time::sleep(headroom).await;
                    return Err(BoundaryError::new(
                        BoundaryKind::RecordingDeadline,
                        "controlled Recording Deadline elapsed",
                    ));
                }
                tokio::time::sleep(self.chunk_delay).await;
            }
            Ok(Some(AudioChunk(vec![0])))
        })
    }

    fn finish(&mut self) -> BoundaryFuture<'_, CapturedAudio> {
        Box::pin(async move {
            if let Some(outcome) = self.recording_outcome.take() {
                let kind = match outcome.as_str() {
                    "empty" => BoundaryKind::EmptyRecording,
                    "too-short" => BoundaryKind::TooShortRecording,
                    "silent" => BoundaryKind::SilentRecording,
                    "over-deadline" => BoundaryKind::RecordingDeadline,
                    _ => BoundaryKind::Capture,
                };
                return Err(BoundaryError::new(
                    kind,
                    format!("controlled {outcome} Recording"),
                ));
            }
            if self.fail_finish {
                Err(BoundaryError::new(
                    BoundaryKind::Capture,
                    "controlled-secret-capture-detail",
                ))
            } else if self.buffer_cap_reached {
                Ok(CapturedAudio::truncated(
                    vec![1_u8; 3_200],
                    CaptureLimit::Buffer,
                ))
            } else {
                Ok(CapturedAudio::new(vec![1_u8; 3_200]))
            }
        })
    }

    fn abort(self: Box<Self>) -> BoundaryFuture<'static, ()> {
        let fail_abort = self.fail_abort;
        let abort_stall = self.abort_stall;
        Box::pin(async move {
            if !abort_stall.is_zero() {
                tokio::time::sleep(abort_stall).await;
            }
            if fail_abort {
                Err(BoundaryError::new(
                    BoundaryKind::Capture,
                    "controlled-abort-detail",
                ))
            } else {
                Ok(())
            }
        })
    }
}

/// A Provider adapter used when its Provider is disabled for this daemon. It
/// performs no network work: `start` opens nothing, `send_audio` drops every
/// chunk, and `complete` resolves immediately with the canonical disabled
/// diagnostic. In the completion barrier this makes the disabled Provider finish
/// instantly without a Source Transcript, so the barrier waits on the other
/// Provider alone and the disabled Provider leaves a visible history entry
/// instead of a silent absence.
struct DisabledProvider {
    provider: Provider,
}

impl DisabledProvider {
    fn new(provider: Provider) -> Self {
        Self { provider }
    }
}

impl TranscriptProvider for DisabledProvider {
    fn start(&mut self, _recording_id: u64) -> Result<Box<dyn ProviderStream>, BoundaryError> {
        Ok(Box::new(DisabledStream {
            provider: self.provider,
        }))
    }
}

struct DisabledStream {
    provider: Provider,
}

impl ProviderStream for DisabledStream {
    fn provider(&self) -> Provider {
        self.provider
    }

    fn send_audio(&mut self, _chunk: AudioChunk) -> BoundaryFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn abort(self: Box<Self>) -> BoundaryFuture<'static, ()> {
        Box::pin(async { Ok(()) })
    }

    fn complete(&mut self, _audio: CapturedAudio) -> BoundaryFuture<'_, SourceTranscript> {
        Box::pin(async {
            Err(BoundaryError::new(
                BoundaryKind::Provider,
                DEEPGRAM_DISABLED_DIAGNOSTIC,
            ))
        })
    }
}

struct ControlledProvider {
    provider: Provider,
    text: String,
    delay: Duration,
    send_stall: Duration,
    /// Blocking stall inside `start`, holding the Recording in Starting long
    /// enough for tests to interleave a shutdown with the start sequence.
    start_stall: Duration,
    start_marker: Option<PathBuf>,
    fail_start_once: bool,
    start_failure_diagnostic: String,
    fail_abort: bool,
    fail_complete: bool,
    fail_send: bool,
}

impl ControlledProvider {
    fn from_env(provider: Provider) -> Self {
        let provider_delay_name = match provider {
            Provider::Deepgram => "VOISU_TEST_DEEPGRAM_DELAY_MS",
            Provider::Groq => "VOISU_TEST_GROQ_DELAY_MS",
        };
        let delay = if std::env::var_os(provider_delay_name).is_some() {
            env_millis(provider_delay_name)
        } else {
            env_millis("VOISU_TEST_PROVIDER_DELAY_MS")
        };
        let send_stall = env_millis("VOISU_TEST_PROVIDER_SEND_STALL_MS");
        // "deepgram" fails the FIRST provider start (nothing but capture is
        // running yet); any other value fails Groq, so capture and Deepgram are
        // already started when the partial-start-failure abort path is
        // exercised.
        let fail_start_once = match std::env::var("VOISU_TEST_PROVIDER_START_FAILURE") {
            Ok(target) if target == "deepgram" => provider == Provider::Deepgram,
            Ok(_) => provider == Provider::Groq,
            Err(_) => false,
        };
        let fail_abort = std::env::var_os("VOISU_TEST_PROVIDER_ABORT_FAILURE").is_some();
        let targets = |name: &str| {
            std::env::var(name)
                .ok()
                .is_some_and(|value| value == provider.secret_service_value() || value == "both")
        };
        let fail_complete = targets("VOISU_TEST_PROVIDER_COMPLETE_FAILURE");
        let fail_send = targets("VOISU_TEST_PROVIDER_SEND_FAILURE");
        let transcript_name = match provider {
            Provider::Deepgram => "VOISU_TEST_DEEPGRAM_TRANSCRIPT",
            Provider::Groq => "VOISU_TEST_GROQ_TRANSCRIPT",
        };
        let text = std::env::var(transcript_name)
            .unwrap_or_else(|_| "controlled Source Transcript".to_owned());
        Self {
            provider,
            text,
            delay,
            send_stall,
            start_stall: env_millis("VOISU_TEST_START_STALL_MS"),
            start_marker: std::env::var_os("VOISU_TEST_START_MARKER").map(PathBuf::from),
            fail_start_once,
            start_failure_diagnostic: std::env::var("VOISU_TEST_PROVIDER_START_DIAGNOSTIC")
                .unwrap_or_else(|_| "controlled-provider-start-detail".to_owned()),
            fail_abort,
            fail_complete,
            fail_send,
        }
    }
}

impl TranscriptProvider for ControlledProvider {
    fn start(&mut self, _recording_id: u64) -> Result<Box<dyn ProviderStream>, BoundaryError> {
        if !self.start_stall.is_zero() {
            if let Some(marker) = &self.start_marker {
                fs::write(marker, b"starting").expect("controlled start marker must be writable");
            }
            // `start` runs inside the actor's `begin_recording` blocking task,
            // so a blocking sleep is the faithful stand-in for a slow adapter.
            std::thread::sleep(self.start_stall);
        }
        if std::mem::take(&mut self.fail_start_once) {
            return Err(BoundaryError::new(
                BoundaryKind::Provider,
                self.start_failure_diagnostic.clone(),
            ));
        }
        Ok(Box::new(ControlledProviderStream {
            provider: self.provider,
            text: self.text.clone(),
            delay: self.delay,
            send_stall: self.send_stall,
            fail_abort: self.fail_abort,
            fail_complete: self.fail_complete,
            fail_send: self.fail_send,
        }))
    }
}

struct ControlledProviderStream {
    provider: Provider,
    text: String,
    delay: Duration,
    send_stall: Duration,
    fail_abort: bool,
    fail_complete: bool,
    fail_send: bool,
}

impl ProviderStream for ControlledProviderStream {
    fn provider(&self) -> Provider {
        self.provider
    }

    fn send_audio(&mut self, _chunk: AudioChunk) -> BoundaryFuture<'_, ()> {
        let send_stall = self.send_stall;
        let fail_send = self.fail_send;
        Box::pin(async move {
            if !send_stall.is_zero() {
                tokio::time::sleep(send_stall).await;
            }
            if fail_send {
                return Err(BoundaryError::new(
                    BoundaryKind::Provider,
                    "controlled-provider-send-detail",
                ));
            }
            Ok(())
        })
    }

    fn abort(self: Box<Self>) -> BoundaryFuture<'static, ()> {
        Box::pin(async move {
            if self.fail_abort {
                Err(BoundaryError::new(
                    BoundaryKind::Provider,
                    "controlled-provider-abort-detail",
                ))
            } else {
                Ok(())
            }
        })
    }

    fn complete(&mut self, _audio: CapturedAudio) -> BoundaryFuture<'_, SourceTranscript> {
        let provider = self.provider;
        let delay = self.delay;
        let fail_complete = self.fail_complete;
        let text = self.text.clone();
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            if fail_complete {
                return Err(BoundaryError::new(
                    BoundaryKind::Provider,
                    "controlled-provider-completion-detail",
                ));
            }
            Ok(SourceTranscript { provider, text })
        })
    }
}

struct ControlledValidator {
    pipeline: TranscriptDecisionPipeline<ControlledReconciliationModel>,
}

impl ControlledValidator {
    fn from_env(intent_reconstruction: bool) -> Self {
        let deadline = if std::env::var_os("VOISU_TEST_RECONCILIATION_DEADLINE_MS").is_some() {
            env_millis("VOISU_TEST_RECONCILIATION_DEADLINE_MS").max(Duration::from_millis(1))
        } else if intent_reconstruction {
            INTENT_RECONSTRUCTION_DEADLINE
        } else {
            RECONCILIATION_DEADLINE
        };
        let model = ControlledReconciliationModel::from_env();
        let pipeline = if intent_reconstruction {
            TranscriptDecisionPipeline::with_intent_reconstruction(model, deadline, Vec::new())
        } else {
            TranscriptDecisionPipeline::new(model, deadline)
        };
        Self { pipeline }
    }
}

impl TranscriptValidator for ControlledValidator {
    fn set_dictionary_terms(&mut self, dictionary_terms: Vec<String>) {
        self.pipeline.set_dictionary_terms(dictionary_terms);
    }

    fn set_user_vocabulary(&mut self, user_vocabulary: Vec<String>) {
        self.pipeline.set_user_vocabulary(user_vocabulary);
    }

    fn set_word_confidences(&mut self, word_confidences: Vec<ProviderWordConfidences>) {
        self.pipeline.set_word_confidences(word_confidences);
    }

    fn validate(
        &mut self,
        sources: Vec<SourceTranscript>,
    ) -> BoundaryFuture<'_, TranscriptDecision> {
        self.pipeline.validate(sources)
    }

    fn prepare(
        &mut self,
        sources: Vec<SourceTranscript>,
    ) -> BoundaryFuture<'_, PreparedTranscriptDecision> {
        Box::pin(self.pipeline.prepare(sources))
    }

    fn reconstruct(
        &mut self,
        attempt: voisu_core::IntentReconstructionAttempt,
    ) -> BoundaryFuture<'_, TranscriptDecision> {
        Box::pin(self.pipeline.reconstruct(attempt))
    }
}

struct ControlledReconciliationModel {
    delay: Duration,
    reconcile_result: Option<String>,
    repair_result: Option<String>,
    fail: bool,
}

impl ControlledReconciliationModel {
    fn from_env() -> Self {
        Self {
            delay: env_millis("VOISU_TEST_RECONCILIATION_DELAY_MS"),
            reconcile_result: std::env::var("VOISU_TEST_RECONCILIATION_RESULT").ok(),
            repair_result: std::env::var("VOISU_TEST_REPAIR_RESULT").ok(),
            fail: std::env::var_os("VOISU_TEST_RECONCILIATION_FAILURE").is_some(),
        }
    }
}

impl ReconciliationModel for ControlledReconciliationModel {
    fn request(
        &mut self,
        kind: ReconciliationKind,
        _sources: Vec<SourceTranscript>,
        _candidate: Option<MergeResult>,
        cancel: Arc<CancelRegistry>,
    ) -> BoundaryFuture<'_, MergeResult> {
        let delay = self.delay;
        let fail = self.fail;
        let result = match kind {
            ReconciliationKind::Reconcile => self.reconcile_result.clone(),
            ReconciliationKind::Repair => self.repair_result.clone(),
        };
        Box::pin(async move {
            if !delay.is_zero() {
                // Honor cancellation during the controlled delay so the
                // pipeline's post-deadline grace await completes promptly, as
                // a cancel-honoring production model would.
                let poll = Duration::from_millis(5);
                let mut waited = Duration::ZERO;
                while waited < delay && !cancel.is_cancelled() {
                    let step = poll.min(delay - waited);
                    tokio::time::sleep(step).await;
                    waited += step;
                }
            }
            if cancel.is_cancelled() {
                return Err(BoundaryError::new(
                    BoundaryKind::Validation,
                    "controlled reconciliation cancelled",
                ));
            }
            if fail {
                return Err(BoundaryError::new(
                    BoundaryKind::Validation,
                    "controlled reconciliation failed",
                ));
            }
            result.map(MergeResult).ok_or_else(|| {
                BoundaryError::new(
                    BoundaryKind::Validation,
                    "controlled reconciliation result missing",
                )
            })
        })
    }

    fn reconstruct_intent(
        &mut self,
        request: voisu_core::IntentReconstructionRequest,
        cancel: Arc<CancelRegistry>,
    ) -> BoundaryFuture<'_, MergeResult> {
        self.request(ReconciliationKind::Reconcile, request.sources, None, cancel)
    }
}

struct ControlledDelivery;

impl DeliveryAdapter for ControlledDelivery {
    fn deliver(&mut self, _transcript: Transcript) -> BoundaryFuture<'_, DeliveryOutcome> {
        if std::env::var_os("VOISU_TEST_DELIVERY_PANIC").is_some()
            && !CONTROLLED_DELIVERY_PANICKED.swap(true, Ordering::SeqCst)
        {
            panic!("controlled Delivery panic");
        }
        Box::pin(async {
            Ok(match std::env::var("VOISU_TEST_DELIVERY_FALLBACK") {
                Ok(reason) => DeliveryOutcome::clipboard_fallback(reason),
                Err(_) => DeliveryOutcome::compositor_submitted(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn replay_fifo_is_rejected_at_the_descriptor_validation_seam() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fixture.pcm");
        let path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a live NUL-terminated pathname and mkfifo does not
        // retain the pointer.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);

        let error = read_fixture(dir.path(), "fixture.pcm").unwrap_err();
        assert_eq!(error.diagnostic(), "fixture must be a regular file");
    }

    #[test]
    fn an_unpaged_client_is_told_when_the_newest_record_cannot_be_represented() {
        // Records are not globally size-bounded, so one record can alone exceed
        // the legacy one-mebibyte frame. Trimming to a zero-record prefix would
        // hand that client a SUCCESSFUL empty history — silent data loss dressed
        // as durable truth. It must be an explicit failure instead.
        let mut record = DiagnosticRecord::new("rec-oversized".to_owned(), 1);
        record.error = Some("e".repeat(LEGACY_MAX_RESPONSE_BYTES + 1));
        let mut response = Response::with_history(vec![record]);

        bound_legacy_history(&mut response).unwrap();

        assert!(!response.ok, "an unrepresentable history is not a success");
        assert!(
            response.history.is_none(),
            "the rejection must carry no history payload: {:?}",
            response.history
        );
        assert!(
            response.message.contains("too large"),
            "the client must be told why: {}",
            response.message
        );
        // Strict `<` leaves the one byte the newline frame delimiter needs.
        assert!(
            serde_json::to_vec(&response).unwrap().len() < LEGACY_MAX_RESPONSE_BYTES,
            "the rejection itself must fit the legacy frame ceiling"
        );
    }

    #[test]
    fn an_empty_history_stays_a_successful_empty_history_for_an_unpaged_client() {
        // The guard above must not turn a genuinely empty history into an error.
        let mut response = Response::with_history(Vec::new());
        bound_legacy_history(&mut response).unwrap();
        assert!(response.ok);
        assert_eq!(response.history.map(|records| records.len()), Some(0));
    }

    #[test]
    fn diagnostic_commands_use_the_diagnostic_write_deadline() {
        assert_eq!(
            command_write_deadline(&Command::History),
            DIAGNOSTIC_RESPONSE_DEADLINE
        );
        assert_eq!(
            command_write_deadline(&Command::Export(voisu_core::ExportCorrelationId::new(
                "rec-1"
            ),)),
            DIAGNOSTIC_RESPONSE_DEADLINE
        );
        assert_eq!(command_write_deadline(&Command::Status), IO_DEADLINE);
    }

    #[tokio::test]
    async fn processing_panic_records_only_the_configured_providers() {
        let dir = tempfile::tempdir().unwrap();
        let diagnostics = Arc::new(
            DiagnosticStore::open(dir.path().join("diagnostics"), RetentionPolicy::default())
                .unwrap(),
        );
        let evidence = base_evidence(7, "configured-provider-panic".to_owned(), Vec::new());
        let processing: JoinHandle<RecordingResult> = tokio::spawn(async {
            panic!("controlled processing panic");
        });
        let (actor, mut messages) = mpsc::channel(1);

        supervise_recording(
            processing,
            true,
            true,
            DeliveryMode::Paste,
            vec![Provider::Groq],
            evidence,
            None,
            false,
            actor,
            Some(Arc::clone(&diagnostics)),
            ProviderReaper::new(),
        )
        .await;

        assert!(matches!(
            messages.recv().await,
            Some(ActorMessage::Completed(_))
        ));
        let history = diagnostics.history().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].provider_failures.len(), 1);
        assert_eq!(history[0].provider_failures[0].provider, Provider::Groq);
        assert_eq!(
            history[0].provider_failures[0].stage,
            ProviderFailureStage::Aborted
        );
        assert_eq!(
            history[0].provider_failures[0].diagnostic,
            "provider outcome is unknown: the Recording processing task failed"
        );
    }

    /// The graceful shutdown must JOIN the actor, never abandon the join on a
    /// deadline: an abandoned actor keeps running detached while it still owns
    /// provider streams, and the final drain can observe an empty supervisor
    /// before those streams drop. The stand-in actor here acknowledges promptly
    /// but keeps working past the abandoned implementation's former 2s join
    /// bound; `shutdown` must not return until that work has finished.
    #[tokio::test]
    async fn shutdown_joins_the_actor_instead_of_abandoning_it_on_a_deadline() {
        let (tx, mut rx) = mpsc::channel(4);
        let reaper = ProviderReaper::new();
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let actor_finished = Arc::clone(&finished);
        let actor = tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if let ActorMessage::Shutdown(ack) = message {
                    let _ = ack.send(());
                    // Live Recording work the actor still owns after
                    // acknowledging — for example a stream whose Drop has not
                    // run yet. It outlasts any former join bound.
                    tokio::time::sleep(Duration::from_millis(2_500)).await;
                    actor_finished.store(true, Ordering::SeqCst);
                    return;
                }
            }
        });

        shutdown(actor, tx, reaper)
            .await
            .expect("shutdown must succeed");
        assert!(
            finished.load(Ordering::SeqCst),
            "shutdown must not return while the actor still runs live work"
        );
    }
}
