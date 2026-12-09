// Nari Labs transcript provider: realtime WebSocket transcription with
// `qwen3-asr`, plus the connect-and-configure key probe.
//
// The Instant Cloud model: while `cloud_model = "instant"`, the daemon runs
// this provider alone in place of Groq and Deepgram. The stream shape mirrors
// `deepgram.rs`: one long-lived I/O task per Recording, adopted by the
// cleanup supervisor on drop, redialed only before any audio was delivered.

use super::prompt_echo::PromptEcho;
use super::*;

/// The one Nari Labs model Voisu requests.
pub const NARILABS_MODEL: &str = "qwen3-asr";

const NARILABS_DEFAULT_URL: &str = "wss://api.narilabs.com/v1/realtime?intent=transcription";

/// Raw PCM bytes per `input_audio_buffer.append`. Base64 grows it to 64,000
/// characters, well inside the server's 128 KiB message limit, and the even
/// length keeps every message on whole 16-bit samples.
const NARILABS_APPEND_MAX_RAW_BYTES: usize = 48_000;

/// Redials cover only failed dials and connections lost before any audio was
/// delivered. Nari Labs has no resume, so a drop after audio fails visibly.
const NARILABS_RECONNECT_ATTEMPTS: usize = 2;

const NARILABS_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);

/// Whole-handshake bound (DNS, TCP, TLS, websocket upgrade) for one dial.
const NARILABS_CONNECT_DEADLINE: Duration = Duration::from_secs(5);

/// Bound on the `session.configured` reply. The server closes a session that
/// is not configured within 10 s; waiting less keeps the failure ours.
const NARILABS_CONFIGURE_DEADLINE: Duration = Duration::from_secs(5);

/// After the end-of-input commit, bound on the server finishing every owed
/// item. Past it the provider fails visibly instead of returning a prefix.
const NARILABS_CLOSE_GRACE: Duration = Duration::from_secs(10);

/// Whole key-probe budget: dial plus configure.
const NARILABS_PROBE_DEADLINE: Duration = Duration::from_secs(8);

const NARILABS_CANCEL_POLL: Duration = Duration::from_millis(100);

/// The `event_id` on the end-of-input commit; the server echoes it as
/// `client_event_id` on the acknowledgement.
const NARILABS_COMMIT_EVENT_ID: &str = "voisu_end_of_input";

/// Language codes `qwen3-asr` accepts. Anything else is sent as `null`, which
/// asks the server to detect the language.
const NARILABS_LANGUAGES: &[&str] = &[
    "ar", "cs", "da", "de", "el", "en", "es", "fa", "fi", "fil", "fr", "hi", "hu", "id", "it",
    "ja", "ko", "mk", "ms", "nl", "pl", "pt", "ro", "ru", "sv", "th", "tr", "vi", "yue", "zh",
];

pub struct NarilabsProvider {
    host: Arc<dyn CloudHost>,
    /// The comma-separated dictionary glossary, sent as the session `prompt`.
    /// Hinglish comes back in Devanagari as often as not; the daemon
    /// romanizes it locally, so the prompt carries no script instruction.
    prompt: String,
    /// The Recording's resolved transcription-language snapshot.
    language: String,
}

impl NarilabsProvider {
    pub fn with_prompt_and_language(
        host: impl CloudHost,
        prompt: String,
        language: String,
    ) -> Self {
        Self {
            host: Arc::new(host),
            prompt,
            language,
        }
    }
}

impl TranscriptProvider for NarilabsProvider {
    fn start(&mut self, _recording_id: u64) -> Result<Box<dyn ProviderStream>, BoundaryError> {
        let credential = self.host.load_credential(Provider::Narilabs)?;
        let url = narilabs_endpoint()?;
        let configure = narilabs_session_configure(
            narilabs_language(&self.language),
            &narilabs_session_prompt(&self.prompt),
        );
        Ok(Box::new(NarilabsStream::connect(
            url,
            credential,
            configure,
            narilabs_prompt_echo(&self.prompt),
            NarilabsTimings::default(),
            self.host.cleanup().clone(),
        )))
    }
}

/// The session prompt: the dictionary glossary alone.
pub fn narilabs_session_prompt(glossary: &str) -> String {
    glossary.trim().trim_end_matches(['.', ',']).to_owned()
}

/// `qwen3-asr` reads its prompt back as the transcript when it hears no
/// speech, so every completed item is filtered against that prompt.
fn narilabs_prompt_echo(glossary: &str) -> PromptEcho {
    PromptEcho::new(glossary, &[])
}

/// The realtime endpoint: Nari Labs itself, or a `VOISU_NARILABS_TRANSCRIPTION_URL`
/// override for tests and local mocks.
fn narilabs_endpoint() -> Result<String, BoundaryError> {
    match std::env::var("VOISU_NARILABS_TRANSCRIPTION_URL") {
        Ok(url) => narilabs_override_url(&url),
        Err(_) => narilabs_streaming_url(NARILABS_DEFAULT_URL),
    }
}

/// An endpoint override receives the key in its `Authorization` header, so a
/// stray environment variable must not be able to send it anywhere but this
/// machine: only a loopback host is accepted.
pub fn narilabs_override_url(base: &str) -> Result<String, BoundaryError> {
    let url = narilabs_streaming_url(base)?;
    let loopback = url::Url::parse(&url).is_ok_and(|parsed| parsed_host_is_loopback(&parsed));
    if !loopback {
        return Err(BoundaryError::new(
            BoundaryKind::Provider,
            "VOISU_NARILABS_TRANSCRIPTION_URL must point at a loopback host",
        ));
    }
    Ok(url)
}

/// Validates the realtime endpoint: `wss`, or plaintext `ws` on loopback only,
/// with no userinfo. `https`/`http` are rewritten to `wss`/`ws`.
pub fn narilabs_streaming_url(base: &str) -> Result<String, BoundaryError> {
    let invalid = || {
        BoundaryError::new(
            BoundaryKind::Provider,
            "Nari Labs endpoint must use WSS except on loopback",
        )
    };
    if !endpoint_raw_string_is_allowed(base) {
        return Err(invalid());
    }
    let normalized = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_owned()
    };
    let url = url::Url::parse(&normalized).map_err(|_| invalid())?;
    if !endpoint_authority_is_allowed(&url) {
        return Err(invalid());
    }
    match url.scheme() {
        "wss" => Ok(normalized),
        "ws" if parsed_host_is_loopback(&url) => Ok(normalized),
        _ => Err(invalid()),
    }
}

/// Maps a resolved transcription language onto a `qwen3-asr` code by its
/// primary subtag (`pt-BR` → `pt`). `None` means auto-detect.
pub fn narilabs_language(language: &str) -> Option<&'static str> {
    let primary = language
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    NARILABS_LANGUAGES
        .iter()
        .copied()
        .find(|code| *code == primary)
}

/// The `session.configure` message: model, language (or `null`), the
/// dictionary prompt when non-empty, and `turn_detection: null` for manual
/// commit, so Voisu owns the end of input.
pub fn narilabs_session_configure(language: Option<&str>, prompt: &str) -> String {
    let mut session = serde_json::json!({
        "model": NARILABS_MODEL,
        "language": language,
        "turn_detection": serde_json::Value::Null,
    });
    let prompt = prompt.trim();
    if !prompt.is_empty() {
        session["prompt"] = serde_json::Value::String(prompt.to_owned());
    }
    serde_json::json!({"type": "session.configure", "session": session}).to_string()
}

fn narilabs_append_message(pcm: &[u8]) -> String {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(pcm);
    format!(r#"{{"type":"input_audio_buffer.append","audio":"{encoded}"}}"#)
}

fn narilabs_commit_message() -> String {
    format!(r#"{{"type":"input_audio_buffer.commit","event_id":"{NARILABS_COMMIT_EVENT_ID}"}}"#)
}

/// A Nari Labs failure with its category's runtime message as the public
/// error. Key and credit failures are permanent: redialing cannot fix them.
fn narilabs_failure(failure: NarilabsFailure, diagnostic: impl Into<String>) -> BoundaryError {
    let error = BoundaryError::new(BoundaryKind::Provider, diagnostic)
        .with_public_message(failure.runtime_message());
    match failure {
        NarilabsFailure::Rejected | NarilabsFailure::NoCredits => error.permanent(),
        NarilabsFailure::Unreachable => error,
    }
}

/// Every failure leaving a Nari Labs stream carries one of the three runtime
/// messages; one not already categorized is `Unreachable`.
fn categorized(error: BoundaryError) -> BoundaryError {
    if NarilabsFailure::from_runtime_message(error.public_message()).is_some() {
        error
    } else {
        error.with_public_message(NarilabsFailure::Unreachable.runtime_message())
    }
}

/// The category of an HTTP status refusing the websocket upgrade.
fn narilabs_http_failure(status: u16) -> NarilabsFailure {
    match status {
        401 | 403 => NarilabsFailure::Rejected,
        // Only 402 is the documented out-of-credits answer. A 429 is a
        // throttle: Unreachable, though a redial would not clear it (see the
        // dial).
        402 => NarilabsFailure::NoCredits,
        _ => NarilabsFailure::Unreachable,
    }
}

/// Turns a server `error` event into a provider failure. Matches on `code`
/// only; `message` is free text and may change.
fn narilabs_error_event(message: &serde_json::Value) -> BoundaryError {
    let code = message
        .pointer("/error/code")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("UNKNOWN");
    let failure = match code {
        "INVALID_API_KEY" => NarilabsFailure::Rejected,
        "INSUFFICIENT_CREDITS" => NarilabsFailure::NoCredits,
        _ => NarilabsFailure::Unreachable,
    };
    narilabs_failure(failure, format!("Nari Labs reported {code}"))
}

/// Assembles the Transcript from `transcript.completed` events. A long
/// Recording yields several items (the server auto-commits at 36 s with
/// `commit_reason: "max_duration"`); their texts are joined with one space in
/// the order the server committed them, which is the order they were spoken.
/// Events for different items can interleave (a partial of a later item
/// before the earlier item's `committed`), so arrival order is not speech
/// order. An item never committed (only possible when input ended with
/// `commit_empty`) follows, in first-seen order. Partials only register an
/// item as owed: they are never part of the Transcript. Each item is stripped
/// of any read-back of the session prompt.
#[derive(Default)]
pub(super) struct NarilabsTranscriptAccumulator {
    echo: PromptEcho,
    /// Every item_id the server referenced, in first-seen order.
    seen_items: Vec<String>,
    /// Item ids in `input_audio_buffer.committed` order.
    committed_items: Vec<String>,
    /// Final text per completed item_id.
    completed: std::collections::HashMap<String, String>,
    /// Set once the end-of-input commit went out; only acknowledgements after
    /// it end the Recording.
    commit_sent: bool,
    /// Set when the server acknowledged the end-of-input commit.
    end_acknowledged: bool,
}

impl NarilabsTranscriptAccumulator {
    fn with_echo(echo: PromptEcho) -> Self {
        Self {
            echo,
            ..Self::default()
        }
    }

    fn note_item(&mut self, item_id: &str) {
        if !self.seen_items.iter().any(|seen| seen == item_id) {
            self.seen_items.push(item_id.to_owned());
        }
    }

    pub(super) fn ingest_partial(&mut self, item_id: &str) {
        self.note_item(item_id);
    }

    pub(super) fn ingest_completed(&mut self, item_id: &str, text: &str) {
        self.note_item(item_id);
        self.completed
            .insert(item_id.to_owned(), text.trim().to_owned());
    }

    pub(super) fn mark_commit_sent(&mut self) {
        self.commit_sent = true;
    }

    /// A `committed` (with its item) or `commit_empty` (no item) event. The
    /// item is owed a completion. Only a reply to Voisu's own commit ends
    /// input: a `committed` must echo its event id, because a `max_duration`
    /// auto-commit acknowledged after Voisu's commit went out would otherwise
    /// end input before the final item is known and silently truncate the
    /// Transcript. An auto-commit is never empty, so `commit_empty` may omit it.
    pub(super) fn ingest_commit_reply(
        &mut self,
        item_id: Option<&str>,
        client_event_id: Option<&str>,
    ) {
        let ours = match item_id {
            Some(item_id) => {
                self.note_item(item_id);
                if !self.committed_items.iter().any(|item| item == item_id) {
                    self.committed_items.push(item_id.to_owned());
                }
                client_event_id == Some(NARILABS_COMMIT_EVENT_ID)
            }
            None => client_event_id.is_none_or(|id| id == NARILABS_COMMIT_EVENT_ID),
        };
        if self.commit_sent && ours {
            self.end_acknowledged = true;
        }
    }

    /// Input ended AND every referenced item has its final text.
    pub(super) fn termination_satisfied(&self) -> bool {
        self.end_acknowledged
            && self
                .seen_items
                .iter()
                .all(|item| self.completed.contains_key(item))
    }

    pub(super) fn text(&self) -> String {
        let uncommitted = self
            .seen_items
            .iter()
            .filter(|item| !self.committed_items.contains(item));
        self.committed_items
            .iter()
            .chain(uncommitted)
            .filter_map(|item| self.completed.get(item))
            .map(|text| self.echo.strip(text))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Frames the stream owner hands to the I/O task: raw PCM (split into append
/// messages by the task) and the end-of-input commit.
pub(super) enum NarilabsOutbound {
    Audio(Vec<u8>),
    Commit,
}

/// Deadlines one stream runs under; tests shorten them.
#[derive(Clone, Copy)]
pub(super) struct NarilabsTimings {
    pub(super) configure: Duration,
    pub(super) close_grace: Duration,
}

impl Default for NarilabsTimings {
    fn default() -> Self {
        Self {
            configure: NARILABS_CONFIGURE_DEADLINE,
            close_grace: NARILABS_CLOSE_GRACE,
        }
    }
}

type NarilabsSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) struct NarilabsStream {
    outbound: Option<tokio::sync::mpsc::UnboundedSender<NarilabsOutbound>>,
    streamed_bytes: usize,
    /// The single websocket I/O task, in a deque so `Drop` hands it to the
    /// cleanup supervisor (await, never abort), as `DeepgramStream` does.
    io_tasks: VecDeque<tokio::task::JoinHandle<Result<(), BoundaryError>>>,
    transcript: Arc<Mutex<NarilabsTranscriptAccumulator>>,
    cancel: Arc<CancelRegistry>,
    shutdown: Arc<tokio::sync::Notify>,
    reaper: CleanupSupervisor,
}

impl NarilabsStream {
    /// Spawns the I/O task for one Recording. Must be called on the runtime;
    /// connect and configure failures surface through `complete()`/`abort()`.
    pub(super) fn connect(
        url: String,
        credential: Credential,
        configure: String,
        echo: PromptEcho,
        timings: NarilabsTimings,
        reaper: CleanupSupervisor,
    ) -> Self {
        let (outbound_tx, outbound_rx) = tokio::sync::mpsc::unbounded_channel();
        let transcript = Arc::new(Mutex::new(NarilabsTranscriptAccumulator::with_echo(echo)));
        let cancel = CancelRegistry::new();
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let io_task = tokio::spawn(narilabs_ws_task(
            NarilabsSession {
                url,
                credential,
                configure,
                timings,
            },
            outbound_rx,
            Arc::clone(&transcript),
            Arc::clone(&cancel),
            Arc::clone(&shutdown),
        ));
        Self {
            outbound: Some(outbound_tx),
            streamed_bytes: 0,
            io_tasks: VecDeque::from([io_task]),
            transcript,
            cancel,
            shutdown,
            reaper,
        }
    }

    fn accumulator(&self) -> std::sync::MutexGuard<'_, NarilabsTranscriptAccumulator> {
        self.transcript
            .lock()
            .expect("Nari Labs transcript accumulator mutex poisoned")
    }
}

impl Drop for NarilabsStream {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.shutdown.notify_waiters();
        self.reaper.adopt(std::mem::take(&mut self.io_tasks));
    }
}

impl ProviderStream for NarilabsStream {
    fn provider(&self) -> Provider {
        Provider::Narilabs
    }

    fn send_audio(&mut self, chunk: AudioChunk) -> BoundaryFuture<'_, ()> {
        Box::pin(async move {
            self.streamed_bytes = self.streamed_bytes.saturating_add(chunk.0.len());
            let outbound = self.outbound.as_ref().ok_or_else(|| {
                BoundaryError::new(BoundaryKind::Provider, "Nari Labs stream already completed")
            })?;
            // A closed channel means the I/O task already failed; its stored
            // error surfaces through `complete()`.
            let _ = outbound.send(NarilabsOutbound::Audio(chunk.0));
            Ok(())
        })
    }

    fn abort(mut self: Box<Self>) -> BoundaryFuture<'static, ()> {
        Box::pin(async move {
            self.cancel.cancel();
            self.shutdown.notify_waiters();
            let mut stored_failure = Ok(());
            while let Some(io_task) = self.io_tasks.front_mut() {
                let joined = io_task.await;
                self.io_tasks.pop_front();
                if let Ok(Err(error)) = joined {
                    stored_failure = Err(categorized(error));
                }
            }
            stored_failure
        })
    }

    fn complete(&mut self, audio: CapturedAudio) -> BoundaryFuture<'_, SourceTranscript> {
        Box::pin(async move {
            let pcm = audio.pcm_s16le_mono_16khz();
            if self.streamed_bytes > pcm.len() {
                return Err(categorized(BoundaryError::new(
                    BoundaryKind::Provider,
                    "Nari Labs stream exceeded the finalized Recording",
                )));
            }
            if let Some(outbound) = self.outbound.take() {
                let tail = &pcm[self.streamed_bytes..];
                if !tail.is_empty() {
                    let _ = outbound.send(NarilabsOutbound::Audio(tail.to_vec()));
                }
                let _ = outbound.send(NarilabsOutbound::Commit);
            }
            // Await without removing the handle first, so a dropped completion
            // future leaves it for `abort()` (see `DeepgramStream::complete`).
            while let Some(io_task) = self.io_tasks.front_mut() {
                let joined = io_task.await;
                self.io_tasks.pop_front();
                joined
                    .map_err(|_| {
                        BoundaryError::new(
                            BoundaryKind::Provider,
                            "Nari Labs streaming task failed",
                        )
                    })
                    .and_then(|result| result)
                    .map_err(categorized)?;
            }
            Ok(SourceTranscript {
                provider: Provider::Narilabs,
                text: self.accumulator().text(),
            })
        })
    }
}

struct NarilabsSession {
    url: String,
    credential: Credential,
    configure: String,
    timings: NarilabsTimings,
}

enum NarilabsConnectionEnd {
    /// Committed and fully answered, outbound dropped, or cancelled.
    Finished,
    /// The transport dropped; the caller decides whether a redial is safe.
    Lost,
}

async fn narilabs_ws_task(
    session: NarilabsSession,
    outbound: tokio::sync::mpsc::UnboundedReceiver<NarilabsOutbound>,
    transcript: Arc<Mutex<NarilabsTranscriptAccumulator>>,
    cancel: Arc<CancelRegistry>,
    shutdown: Arc<tokio::sync::Notify>,
) -> Result<(), BoundaryError> {
    // Arm the shutdown wakeup before any other await; see `deepgram_ws_task`.
    let shutdown_notified = shutdown.notified();
    tokio::pin!(shutdown_notified);
    let sessions = narilabs_ws_sessions(session, outbound, transcript, Arc::clone(&cancel));
    tokio::pin!(sessions);
    if cancel.is_cancelled() {
        return Ok(());
    }
    tokio::select! {
        result = &mut sessions => result,
        _ = &mut shutdown_notified => Ok(()),
    }
}

async fn narilabs_ws_sessions(
    session: NarilabsSession,
    mut outbound: tokio::sync::mpsc::UnboundedReceiver<NarilabsOutbound>,
    transcript: Arc<Mutex<NarilabsTranscriptAccumulator>>,
    cancel: Arc<CancelRegistry>,
) -> Result<(), BoundaryError> {
    let mut reconnects_left = NARILABS_RECONNECT_ATTEMPTS;
    let mut pending: Option<NarilabsOutbound> = None;
    let mut audio_delivered = false;
    let lost = || {
        BoundaryError::new(
            BoundaryKind::Provider,
            "Nari Labs streaming connection lost",
        )
    };
    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let socket =
            match narilabs_ws_connect_cancellable(&session.url, &session.credential, &cancel).await
            {
                Ok(socket) => socket,
                Err(error) => {
                    if cancel.is_cancelled() {
                        return Ok(());
                    }
                    // A refused key or spent credits answer the same way on
                    // every dial.
                    if reconnects_left == 0 || error.is_permanent() {
                        return Err(error);
                    }
                    reconnects_left -= 1;
                    tokio::time::sleep(NARILABS_RECONNECT_BACKOFF).await;
                    continue;
                }
            };
        match drive_narilabs_connection(
            socket,
            &session,
            &mut outbound,
            &mut pending,
            &mut audio_delivered,
            &transcript,
            &cancel,
        )
        .await?
        {
            NarilabsConnectionEnd::Finished => return Ok(()),
            NarilabsConnectionEnd::Lost => {
                // Audio the dropped socket accepted cannot be replayed: a
                // redial would return a Transcript with a silent gap.
                if audio_delivered || reconnects_left == 0 {
                    return Err(lost());
                }
                reconnects_left -= 1;
                tokio::time::sleep(NARILABS_RECONNECT_BACKOFF).await;
            }
        }
    }
}

fn narilabs_request(
    url: &str,
    credential: &Credential,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, BoundaryError> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let mut request = url.into_client_request().map_err(|_| {
        BoundaryError::new(BoundaryKind::Provider, "Nari Labs streaming URL is invalid")
    })?;
    let bearer = format!("Bearer {}", credential.expose_to_boundary());
    request.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
        bearer.parse().map_err(|_| {
            BoundaryError::new(
                BoundaryKind::Provider,
                "Nari Labs credential is not header-safe",
            )
        })?,
    );
    Ok(request)
}

/// Dials with a bounded handshake that also observes cancellation, so an
/// abort never waits on a slow DNS or TLS dial.
async fn narilabs_ws_connect_cancellable(
    url: &str,
    credential: &Credential,
    cancel: &CancelRegistry,
) -> Result<NarilabsSocket, BoundaryError> {
    let connect = tokio_tungstenite::connect_async(narilabs_request(url, credential)?);
    tokio::pin!(connect);
    let deadline = tokio::time::sleep(NARILABS_CONNECT_DEADLINE);
    tokio::pin!(deadline);
    let mut ticks = tokio::time::interval(NARILABS_CANCEL_POLL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            result = &mut connect => {
                let (socket, _response) = result.map_err(|error| match error {
                    tokio_tungstenite::tungstenite::Error::Http(response) => {
                        let status = response.status().as_u16();
                        let error = narilabs_failure(
                            narilabs_http_failure(status),
                            format!("Nari Labs refused the websocket upgrade: HTTP {status}"),
                        );
                        // A throttled dial is not retried: it would only be
                        // throttled again.
                        if status == 429 { error.permanent() } else { error }
                    }
                    _ => BoundaryError::new(BoundaryKind::Provider, "Nari Labs websocket connect failed"),
                })?;
                return Ok(socket);
            }
            _ = &mut deadline => {
                return Err(BoundaryError::new(
                    BoundaryKind::Provider,
                    "Nari Labs websocket connect deadline elapsed",
                ));
            }
            _ = ticks.tick() => {
                if cancel.is_cancelled() {
                    return Err(BoundaryError::new(
                        BoundaryKind::Provider,
                        "Nari Labs websocket connect cancelled",
                    ));
                }
            }
        }
    }
}

/// Drives one connection. Sends `session.configure` and waits (bounded) for
/// `session.configured` before any audio goes out; then forwards audio as
/// append messages and, after the commit, drains until every owed item has
/// completed. Server `error` events, malformed frames, a missing
/// configuration reply, and an unfinished drain are fatal; a transport drop
/// returns `Lost`.
#[allow(clippy::too_many_arguments)]
async fn drive_narilabs_connection(
    socket: NarilabsSocket,
    session: &NarilabsSession,
    outbound: &mut tokio::sync::mpsc::UnboundedReceiver<NarilabsOutbound>,
    pending: &mut Option<NarilabsOutbound>,
    audio_delivered: &mut bool,
    transcript: &Arc<Mutex<NarilabsTranscriptAccumulator>>,
    cancel: &CancelRegistry,
) -> Result<NarilabsConnectionEnd, BoundaryError> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let (mut sink, mut stream) = socket.split();
    let mut ticks = tokio::time::interval(NARILABS_CANCEL_POLL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    if sink
        .send(Message::Text(session.configure.clone()))
        .await
        .is_err()
    {
        return Ok(NarilabsConnectionEnd::Lost);
    }
    let configure_deadline = tokio::time::Instant::now() + session.timings.configure;
    loop {
        tokio::select! {
            incoming = stream.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    if matches!(ingest_narilabs_message(transcript, &text)?, NarilabsMessageKind::Configured) {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                    return Ok(NarilabsConnectionEnd::Lost);
                }
                Some(Ok(_)) => {}
            },
            _ = ticks.tick() => {
                if cancel.is_cancelled() {
                    let _ = sink.send(Message::Close(None)).await;
                    return Ok(NarilabsConnectionEnd::Finished);
                }
                if tokio::time::Instant::now() >= configure_deadline {
                    let _ = sink.send(Message::Close(None)).await;
                    return Err(BoundaryError::new(
                        BoundaryKind::Provider,
                        "Nari Labs did not confirm session.configure",
                    ));
                }
            }
        }
    }

    let mut draining_deadline: Option<tokio::time::Instant> = None;
    let mut next_frame = pending.take();
    loop {
        if let Some(frame) = next_frame.take() {
            match frame {
                NarilabsOutbound::Audio(pcm) => {
                    let mut sent_any = false;
                    for slice in pcm.chunks(NARILABS_APPEND_MAX_RAW_BYTES) {
                        if sink
                            .send(Message::Text(narilabs_append_message(slice)))
                            .await
                            .is_err()
                        {
                            if sent_any {
                                *audio_delivered = true;
                            } else {
                                *pending = Some(NarilabsOutbound::Audio(pcm));
                            }
                            return Ok(NarilabsConnectionEnd::Lost);
                        }
                        sent_any = true;
                    }
                    *audio_delivered |= sent_any;
                }
                NarilabsOutbound::Commit => {
                    if sink
                        .send(Message::Text(narilabs_commit_message()))
                        .await
                        .is_err()
                    {
                        *pending = Some(NarilabsOutbound::Commit);
                        return Ok(NarilabsConnectionEnd::Lost);
                    }
                    transcript
                        .lock()
                        .expect("Nari Labs transcript accumulator mutex poisoned")
                        .mark_commit_sent();
                    draining_deadline =
                        Some(tokio::time::Instant::now() + session.timings.close_grace);
                }
            }
            continue;
        }
        tokio::select! {
            frame = outbound.recv(), if draining_deadline.is_none() => {
                let Some(frame) = frame else {
                    // Owner dropped without `complete()`: close and finish.
                    let _ = sink.send(Message::Close(None)).await;
                    return Ok(NarilabsConnectionEnd::Finished);
                };
                next_frame = Some(frame);
            }
            incoming = stream.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    ingest_narilabs_message(transcript, &text)?;
                    if draining_deadline.is_some() && termination_satisfied(transcript) {
                        let _ = sink.send(Message::Close(None)).await;
                        return Ok(NarilabsConnectionEnd::Finished);
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                    if draining_deadline.is_none() {
                        return Ok(NarilabsConnectionEnd::Lost);
                    }
                    // Closed after the commit before every item completed:
                    // the Transcript may be truncated.
                    return Err(BoundaryError::new(
                        BoundaryKind::Provider,
                        "Nari Labs closed before the final transcript",
                    ));
                }
                Some(Ok(_)) => {}
            },
            _ = ticks.tick() => {
                if cancel.is_cancelled() {
                    let _ = sink.send(Message::Close(None)).await;
                    return Ok(NarilabsConnectionEnd::Finished);
                }
                if draining_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                    let _ = sink.send(Message::Close(None)).await;
                    return Err(BoundaryError::new(
                        BoundaryKind::Provider,
                        "Nari Labs did not finish the transcript within the close grace",
                    ));
                }
            }
        }
    }
}

fn termination_satisfied(transcript: &Arc<Mutex<NarilabsTranscriptAccumulator>>) -> bool {
    transcript
        .lock()
        .expect("Nari Labs transcript accumulator mutex poisoned")
        .termination_satisfied()
}

pub(super) enum NarilabsMessageKind {
    Configured,
    Other,
}

/// Parses one inbound text frame. An `error` event, non-JSON, and a
/// transcript or commit event missing the fields Voisu relies on are fatal.
/// Unknown event types are tolerated so server additions never break a
/// Recording.
pub(super) fn ingest_narilabs_message(
    transcript: &Arc<Mutex<NarilabsTranscriptAccumulator>>,
    text: &str,
) -> Result<NarilabsMessageKind, BoundaryError> {
    let malformed = || {
        BoundaryError::new(
            BoundaryKind::Provider,
            "Nari Labs sent a malformed streaming message",
        )
    };
    let message = serde_json::from_str::<serde_json::Value>(text).map_err(|_| malformed())?;
    let field = |name: &str| message.get(name).and_then(serde_json::Value::as_str);
    let accumulator = || {
        transcript
            .lock()
            .expect("Nari Labs transcript accumulator mutex poisoned")
    };
    match field("type") {
        Some("error") => return Err(narilabs_error_event(&message)),
        Some("session.configured") => return Ok(NarilabsMessageKind::Configured),
        Some("transcript.partial") => {
            accumulator().ingest_partial(field("item_id").ok_or_else(malformed)?);
        }
        Some("transcript.completed") => {
            let item_id = field("item_id").ok_or_else(malformed)?;
            let text = field("transcript").ok_or_else(malformed)?;
            accumulator().ingest_completed(item_id, text);
        }
        Some("input_audio_buffer.committed") => {
            let item_id = field("item_id").ok_or_else(malformed)?;
            accumulator().ingest_commit_reply(Some(item_id), field("client_event_id"));
        }
        Some("input_audio_buffer.commit_empty") => {
            accumulator().ingest_commit_reply(None, field("client_event_id"));
        }
        _ => {}
    }
    Ok(NarilabsMessageKind::Other)
}

/// Key probe: dial, configure, and read the verdict. `session.configured`
/// means the key works; no audio is ever sent. Transport trouble is
/// `Unreachable`, never a wrong-key verdict.
pub async fn narilabs_key_status(credential: Credential) -> ProviderKeyStatus {
    let Ok(url) = narilabs_endpoint() else {
        return ProviderKeyStatus::Unreachable;
    };
    tokio::time::timeout(NARILABS_PROBE_DEADLINE, narilabs_probe(&url, &credential))
        .await
        .unwrap_or(ProviderKeyStatus::Unreachable)
}

pub(super) async fn narilabs_probe(url: &str, credential: &Credential) -> ProviderKeyStatus {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{Error, Message};

    let Ok(request) = narilabs_request(url, credential) else {
        return ProviderKeyStatus::InvalidKey;
    };
    let mut socket = match tokio_tungstenite::connect_async(request).await {
        Ok((socket, _response)) => socket,
        Err(Error::Http(response)) => {
            return match narilabs_http_failure(response.status().as_u16()) {
                NarilabsFailure::Rejected => ProviderKeyStatus::InvalidKey,
                NarilabsFailure::NoCredits => ProviderKeyStatus::QuotaExhausted,
                NarilabsFailure::Unreachable => ProviderKeyStatus::Unreachable,
            };
        }
        Err(_) => return ProviderKeyStatus::Unreachable,
    };
    let configure = narilabs_session_configure(None, "");
    if socket.send(Message::Text(configure)).await.is_err() {
        return ProviderKeyStatus::Unreachable;
    }
    let status = loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                let Ok(message) = serde_json::from_str::<serde_json::Value>(&text) else {
                    break ProviderKeyStatus::Unreachable;
                };
                match message.get("type").and_then(serde_json::Value::as_str) {
                    Some("session.configured") => break ProviderKeyStatus::Valid,
                    Some("error") => {
                        break match message
                            .pointer("/error/code")
                            .and_then(serde_json::Value::as_str)
                        {
                            Some("INVALID_API_KEY") => ProviderKeyStatus::InvalidKey,
                            Some("INSUFFICIENT_CREDITS") => ProviderKeyStatus::QuotaExhausted,
                            Some("CONCURRENCY_LIMIT_EXCEEDED" | "UPSTREAM_RATE_LIMITED") => {
                                ProviderKeyStatus::RateLimited
                            }
                            _ => ProviderKeyStatus::Unreachable,
                        };
                    }
                    _ => {}
                }
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => break ProviderKeyStatus::Unreachable,
        }
    };
    let _ = socket.close(None).await;
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    type ServerSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    const TEST_GLOSSARY: &str = "Voisu, Hyprland, omarchy, waybar, Claude Code, Groq, Deepgram";

    async fn mock_listener() -> (tokio::net::TcpListener, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}/v1/realtime?intent=transcription",
            listener.local_addr().unwrap()
        );
        (listener, url)
    }

    fn test_stream(url: &str, configure: Duration, reaper: &CleanupSupervisor) -> NarilabsStream {
        NarilabsStream::connect(
            narilabs_streaming_url(url).expect("test endpoint is loopback"),
            Credential::new("test-key".to_owned()).expect("valid test credential"),
            narilabs_session_configure(Some("en"), &narilabs_session_prompt(TEST_GLOSSARY)),
            narilabs_prompt_echo(TEST_GLOSSARY),
            NarilabsTimings {
                configure,
                close_grace: Duration::from_secs(3),
            },
            reaper.clone(),
        )
    }

    /// Accepts one websocket and returns it with its Authorization header.
    #[allow(clippy::result_large_err)]
    async fn accept(listener: &tokio::net::TcpListener) -> (ServerSocket, String) {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let (tcp, _) = listener.accept().await.unwrap();
        let authorization = Arc::new(Mutex::new(String::new()));
        let capture = Arc::clone(&authorization);
        let socket = tokio_tungstenite::accept_hdr_async(
            tcp,
            move |request: &Request, response: Response| {
                *capture.lock().unwrap() = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                Ok(response)
            },
        )
        .await
        .unwrap();
        let authorization = authorization.lock().unwrap().clone();
        (socket, authorization)
    }

    /// The next JSON text frame, or `None` once the client closed.
    async fn next_json(socket: &mut ServerSocket) -> Option<serde_json::Value> {
        loop {
            match socket.next().await? {
                Ok(Message::Text(text)) => return Some(serde_json::from_str(&text).unwrap()),
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    async fn send(socket: &mut ServerSocket, value: serde_json::Value) {
        socket.send(Message::Text(value.to_string())).await.unwrap();
    }

    fn decode_append(message: &serde_json::Value) -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(message["audio"].as_str().unwrap())
            .unwrap()
    }

    /// Reads until the client closes, so its Close frame is never racing a
    /// dropped server socket.
    async fn drain_until_close(socket: &mut ServerSocket) {
        while next_json(socket).await.is_some() {}
    }

    fn committed(item_id: &str, client_event_id: Option<&str>) -> serde_json::Value {
        let mut value = serde_json::json!({
            "type": "input_audio_buffer.committed",
            "item_id": item_id,
        });
        if let Some(id) = client_event_id {
            value["client_event_id"] = id.into();
        }
        value
    }

    fn completed(item_id: &str, text: &str, reason: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "transcript.completed",
            "item_id": item_id,
            "transcript": text,
            "commit_reason": reason,
        })
    }

    fn partial(item_id: &str, text: &str) -> serde_json::Value {
        serde_json::json!({"type": "transcript.partial", "item_id": item_id, "transcript": text})
    }

    fn error_event(code: &str) -> serde_json::Value {
        serde_json::json!({"type": "error", "error": {"code": code, "message": "free text"}})
    }

    #[tokio::test]
    async fn streams_after_configure_and_returns_the_committed_transcript() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(async move {
            let (mut socket, authorization) = accept(&listener).await;
            let configure = next_json(&mut socket).await.unwrap();
            send(
                &mut socket,
                serde_json::json!({"type": "session.configured"}),
            )
            .await;
            let mut audio = Vec::new();
            while let Some(message) = next_json(&mut socket).await {
                match message["type"].as_str().unwrap() {
                    "input_audio_buffer.append" => {
                        audio.extend(decode_append(&message));
                        send(&mut socket, partial("item-1", "Hello")).await;
                    }
                    "input_audio_buffer.commit" => {
                        assert_eq!(message["event_id"], NARILABS_COMMIT_EVENT_ID);
                        send(
                            &mut socket,
                            committed("item-1", Some(NARILABS_COMMIT_EVENT_ID)),
                        )
                        .await;
                        send(&mut socket, completed("item-1", " Hello world. ", "manual")).await;
                        break;
                    }
                    other => panic!("unexpected client message {other}"),
                }
            }
            drain_until_close(&mut socket).await;
            (authorization, configure, audio)
        });

        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, Duration::from_secs(2), &reaper);
        let mut pcm = Vec::new();
        for chunk in [vec![1u8; 64], vec![2u8; 64]] {
            pcm.extend_from_slice(&chunk);
            stream.send_audio(AudioChunk(chunk)).await.unwrap();
        }
        // An un-streamed tail that `complete()` must top up before the commit.
        pcm.extend_from_slice(&[3u8; 32]);
        let transcript = stream
            .complete(CapturedAudio::new(pcm.clone()))
            .await
            .unwrap();
        assert_eq!(transcript.provider, Provider::Narilabs);
        assert_eq!(transcript.text, "Hello world.");

        let (authorization, configure, audio) = server.await.unwrap();
        assert_eq!(authorization, "Bearer test-key");
        assert_eq!(configure["type"], "session.configure");
        assert_eq!(configure["session"]["model"], "qwen3-asr");
        assert_eq!(configure["session"]["language"], "en");
        assert_eq!(configure["session"]["prompt"], TEST_GLOSSARY);
        assert!(configure["session"]["turn_detection"].is_null());
        assert_eq!(audio, pcm, "every PCM byte must arrive, in order");
        drop(stream);
        assert!(reaper.drain(Duration::from_secs(2)).await);
        assert_eq!(reaper.pending(), 0);
    }

    /// The bench and a real 84 s Recording: given no speech, `qwen3-asr`
    /// returns its session prompt as an item, at the start or mid-Recording.
    #[tokio::test]
    async fn every_item_is_stripped_of_a_read_back_prompt() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(async move {
            let (mut socket, _) = accept(&listener).await;
            next_json(&mut socket).await.unwrap();
            send(
                &mut socket,
                serde_json::json!({"type": "session.configured"}),
            )
            .await;
            let prompt_echo = format!("{TEST_GLOSSARY}.");
            while let Some(message) = next_json(&mut socket).await {
                if message["type"] == "input_audio_buffer.commit" {
                    for (item, text) in [
                        ("a", format!("{TEST_GLOSSARY} So the plan is simple.")),
                        ("b", prompt_echo.clone()),
                        ("c", "Ask Claude Code to fix waybar.".to_owned()),
                    ] {
                        send(&mut socket, completed(item, &text, "max_duration")).await;
                    }
                    send(
                        &mut socket,
                        serde_json::json!({
                            "type": "input_audio_buffer.commit_empty",
                            "client_event_id": NARILABS_COMMIT_EVENT_ID,
                        }),
                    )
                    .await;
                    break;
                }
            }
            drain_until_close(&mut socket).await;
        });
        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, Duration::from_secs(2), &reaper);
        let transcript = stream
            .complete(CapturedAudio::new(vec![1u8; 64]))
            .await
            .unwrap();
        assert_eq!(
            transcript.text,
            "So the plan is simple. Ask Claude Code to fix waybar."
        );
        server.await.unwrap();
    }

    #[test]
    fn an_item_that_only_echoes_the_prompt_leaves_an_empty_transcript() {
        let mut accumulator =
            NarilabsTranscriptAccumulator::with_echo(narilabs_prompt_echo(TEST_GLOSSARY));
        accumulator.ingest_completed("a", &narilabs_session_prompt(TEST_GLOSSARY));
        assert_eq!(accumulator.text(), "");
    }

    #[test]
    fn the_session_prompt_is_the_glossary_alone() {
        assert_eq!(narilabs_session_prompt(""), "");
        assert_eq!(narilabs_session_prompt("Voisu, Groq."), "Voisu, Groq");
    }

    #[tokio::test]
    async fn joins_max_duration_items_and_waits_for_the_reply_to_its_own_commit() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(async move {
            let (mut socket, _) = accept(&listener).await;
            next_json(&mut socket).await.unwrap();
            send(
                &mut socket,
                serde_json::json!({"type": "session.configured"}),
            )
            .await;
            let mut audio = Vec::new();
            let mut appends = 0;
            while let Some(message) = next_json(&mut socket).await {
                match message["type"].as_str().unwrap() {
                    "input_audio_buffer.append" => {
                        let bytes = decode_append(&message);
                        assert!(bytes.len() <= NARILABS_APPEND_MAX_RAW_BYTES);
                        audio.extend(bytes);
                        appends += 1;
                        if appends == 1 {
                            // The server auto-committed the first 36 s.
                            send(&mut socket, partial("item-a", "Hello")).await;
                            send(
                                &mut socket,
                                completed("item-a", "Hello world.", "max_duration"),
                            )
                            .await;
                            // No partial for item-b: Voisu first learns of it
                            // from the reply to its own commit.
                        }
                    }
                    "input_audio_buffer.commit" => {
                        // The auto-commit's acknowledgement lands after Voisu's
                        // commit went out; it must not end input early.
                        // The client checks for the end after every message,
                        // so no pause is needed for an early end to show.
                        send(&mut socket, committed("item-a", None)).await;
                        send(
                            &mut socket,
                            committed("item-b", Some(NARILABS_COMMIT_EVENT_ID)),
                        )
                        .await;
                        send(
                            &mut socket,
                            completed("item-b", "Second utterance.", "manual"),
                        )
                        .await;
                        break;
                    }
                    other => panic!("unexpected client message {other}"),
                }
            }
            drain_until_close(&mut socket).await;
            (audio, appends)
        });

        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, Duration::from_secs(2), &reaper);
        let first = vec![7u8; 1_000];
        stream.send_audio(AudioChunk(first.clone())).await.unwrap();
        // A 100,000-byte tail goes out as three append messages.
        let mut pcm = first;
        pcm.extend(std::iter::repeat_n(9u8, 100_000));
        let transcript = stream
            .complete(CapturedAudio::new(pcm.clone()))
            .await
            .unwrap();
        assert_eq!(transcript.text, "Hello world. Second utterance.");
        let (audio, appends) = server.await.unwrap();
        assert_eq!(audio, pcm);
        assert_eq!(appends, 4);
    }

    #[tokio::test]
    async fn commit_empty_ends_input_and_keeps_the_items_already_completed() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(async move {
            let (mut socket, _) = accept(&listener).await;
            next_json(&mut socket).await.unwrap();
            send(
                &mut socket,
                serde_json::json!({"type": "session.configured"}),
            )
            .await;
            while let Some(message) = next_json(&mut socket).await {
                match message["type"].as_str().unwrap() {
                    "input_audio_buffer.append" => {
                        send(
                            &mut socket,
                            completed("item-a", "Only this.", "max_duration"),
                        )
                        .await;
                    }
                    "input_audio_buffer.commit" => {
                        send(
                            &mut socket,
                            serde_json::json!({"type": "input_audio_buffer.commit_empty"}),
                        )
                        .await;
                        break;
                    }
                    other => panic!("unexpected client message {other}"),
                }
            }
            drain_until_close(&mut socket).await;
        });

        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, Duration::from_secs(2), &reaper);
        stream.send_audio(AudioChunk(vec![1u8; 64])).await.unwrap();
        let transcript = stream
            .complete(CapturedAudio::new(vec![1u8; 64]))
            .await
            .unwrap();
        assert_eq!(transcript.text, "Only this.");
        server.await.unwrap();
    }

    /// Runs one Recording against a server that answers with `error_code`
    /// either at configure time or after the first append.
    async fn recording_with_server_error(
        error_code: &'static str,
        after_audio: bool,
    ) -> BoundaryError {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(async move {
            let (mut socket, _) = accept(&listener).await;
            next_json(&mut socket).await.unwrap();
            if after_audio {
                send(
                    &mut socket,
                    serde_json::json!({"type": "session.configured"}),
                )
                .await;
                next_json(&mut socket).await.unwrap();
            }
            send(&mut socket, error_event(error_code)).await;
            drain_until_close(&mut socket).await;
            listener
        });
        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, Duration::from_secs(2), &reaper);
        stream.send_audio(AudioChunk(vec![1u8; 64])).await.unwrap();
        let error = stream
            .complete(CapturedAudio::new(vec![1u8; 64]))
            .await
            .expect_err("a server error must fail the Recording visibly");
        drop(stream);
        assert_no_redial(server.await.unwrap());
        error
    }

    /// Asserts nothing dialed `listener` again. Call only once the stream's
    /// I/O task has finished (`complete()` returned): any redial it made has
    /// by then finished its TCP handshake, so it waits in the accept backlog.
    fn assert_no_redial(listener: tokio::net::TcpListener) {
        let listener = listener.into_std().unwrap();
        listener.set_nonblocking(true).unwrap();
        match listener.accept() {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("the provider redialed: {other:?}"),
        }
    }

    #[tokio::test]
    async fn invalid_api_key_fails_as_rejected() {
        let error = recording_with_server_error("INVALID_API_KEY", false).await;
        assert_eq!(error.kind(), BoundaryKind::Provider);
        assert!(
            error.diagnostic().contains("INVALID_API_KEY"),
            "{}",
            error.diagnostic()
        );
        assert_eq!(
            error.public_message(),
            NarilabsFailure::Rejected.runtime_message()
        );
    }

    #[tokio::test]
    async fn insufficient_credits_mid_recording_fails_as_no_credits() {
        let error = recording_with_server_error("INSUFFICIENT_CREDITS", true).await;
        assert!(
            error.diagnostic().contains("INSUFFICIENT_CREDITS"),
            "{}",
            error.diagnostic()
        );
        assert_eq!(
            error.public_message(),
            NarilabsFailure::NoCredits.runtime_message()
        );
    }

    #[tokio::test]
    async fn a_rate_limited_session_fails_as_unreachable() {
        let error = recording_with_server_error("UPSTREAM_RATE_LIMITED", true).await;
        assert_eq!(
            error.public_message(),
            NarilabsFailure::Unreachable.runtime_message()
        );
    }

    /// Refuses one websocket upgrade with `status`, then reports whether the
    /// stream dialed again.
    async fn recording_refused_at_upgrade(status: u16) -> BoundaryError {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let read = tcp.read(&mut buffer).await.unwrap();
                assert!(read > 0, "client closed before its upgrade request");
                request.extend_from_slice(&buffer[..read]);
            }
            tcp.write_all(
                format!(
                    "HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            tcp.shutdown().await.unwrap();
            listener
        });
        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, Duration::from_secs(2), &reaper);
        let error = stream
            .complete(CapturedAudio::new(vec![1u8; 64]))
            .await
            .expect_err("a refused upgrade must fail the Recording");
        drop(stream);
        assert_no_redial(server.await.unwrap());
        error
    }

    #[tokio::test]
    async fn a_refused_key_spent_credits_or_a_throttle_at_upgrade_fail_once_without_a_redial() {
        for (status, failure) in [
            (401, NarilabsFailure::Rejected),
            (403, NarilabsFailure::Rejected),
            (402, NarilabsFailure::NoCredits),
            (429, NarilabsFailure::Unreachable),
        ] {
            let error = recording_refused_at_upgrade(status).await;
            assert!(error.is_permanent(), "HTTP {status}");
            assert_eq!(
                error.public_message(),
                failure.runtime_message(),
                "HTTP {status}"
            );
            assert!(
                error.diagnostic().contains(&status.to_string()),
                "{}",
                error.diagnostic()
            );
        }
    }

    #[tokio::test]
    async fn an_unconfirmed_configure_fails_within_its_deadline() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(async move {
            let (mut socket, _) = accept(&listener).await;
            let configure = next_json(&mut socket).await.unwrap();
            // Never answers; any append before session.configured is a bug.
            let mut appended = false;
            while let Some(message) = next_json(&mut socket).await {
                appended |= message["type"] == "input_audio_buffer.append";
            }
            (configure, appended)
        });
        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, Duration::from_millis(300), &reaper);
        stream.send_audio(AudioChunk(vec![1u8; 64])).await.unwrap();
        let error = stream
            .complete(CapturedAudio::new(vec![1u8; 64]))
            .await
            .expect_err("a missing session.configured must fail");
        // The configure deadline's own failure, not the close grace's or a
        // connect deadline's: that alone shows which bound fired.
        assert!(
            error
                .diagnostic()
                .contains("did not confirm session.configure"),
            "{}",
            error.diagnostic()
        );
        assert_eq!(
            error.public_message(),
            NarilabsFailure::Unreachable.runtime_message()
        );
        let (configure, appended) = server.await.unwrap();
        assert_eq!(configure["type"], "session.configure");
        assert!(!appended, "audio went out before session.configured");
    }

    #[tokio::test]
    async fn a_drop_after_audio_fails_without_replaying_it() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(async move {
            let (mut socket, _) = accept(&listener).await;
            next_json(&mut socket).await.unwrap();
            send(
                &mut socket,
                serde_json::json!({"type": "session.configured"}),
            )
            .await;
            let first = next_json(&mut socket).await.unwrap();
            assert_eq!(first["type"], "input_audio_buffer.append");
            drop(socket);
            listener
        });
        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, Duration::from_secs(2), &reaper);
        stream.send_audio(AudioChunk(vec![1u8; 64])).await.unwrap();
        let error = stream
            .complete(CapturedAudio::new(vec![1u8; 128]))
            .await
            .expect_err("a drop after audio must fail visibly");
        assert!(
            error.diagnostic().starts_with("Nari Labs"),
            "{}",
            error.diagnostic()
        );
        // Audio already delivered must never be replayed on a new dial.
        assert_no_redial(server.await.unwrap());
    }

    #[tokio::test]
    async fn key_probe_configures_without_audio_and_classifies_the_reply() {
        let cases = [
            (
                serde_json::json!({"type": "session.configured"}),
                ProviderKeyStatus::Valid,
            ),
            (
                error_event("INVALID_API_KEY"),
                ProviderKeyStatus::InvalidKey,
            ),
            (
                error_event("INSUFFICIENT_CREDITS"),
                ProviderKeyStatus::QuotaExhausted,
            ),
            (
                error_event("CONCURRENCY_LIMIT_EXCEEDED"),
                ProviderKeyStatus::RateLimited,
            ),
            (
                error_event("INTERNAL_ERROR"),
                ProviderKeyStatus::Unreachable,
            ),
        ];
        for (reply, expected) in cases {
            let (listener, url) = mock_listener().await;
            let server = tokio::spawn(async move {
                let (mut socket, authorization) = accept(&listener).await;
                let configure = next_json(&mut socket).await.unwrap();
                send(&mut socket, reply).await;
                let mut later = Vec::new();
                while let Some(message) = next_json(&mut socket).await {
                    later.push(message);
                }
                (authorization, configure, later)
            });
            let credential = Credential::new("probe-key".to_owned()).unwrap();
            assert_eq!(narilabs_probe(&url, &credential).await, expected);
            let (authorization, configure, later) = server.await.unwrap();
            assert_eq!(authorization, "Bearer probe-key");
            assert_eq!(configure["session"]["model"], "qwen3-asr");
            assert!(
                later.is_empty(),
                "the probe sent more than configure: {later:?}"
            );
        }
    }

    #[test]
    fn only_402_means_no_credits_and_a_429_is_a_throttle() {
        assert_eq!(narilabs_http_failure(402), NarilabsFailure::NoCredits);
        assert_eq!(narilabs_http_failure(429), NarilabsFailure::Unreachable);
        assert_eq!(narilabs_http_failure(401), NarilabsFailure::Rejected);
    }

    #[test]
    fn only_a_reply_to_voisus_own_commit_ends_input() {
        let mut accumulator = NarilabsTranscriptAccumulator::default();
        accumulator.ingest_completed("a", "First.");
        accumulator.ingest_commit_reply(Some("a"), None);
        assert!(!accumulator.termination_satisfied(), "before the commit");
        accumulator.mark_commit_sent();
        accumulator.ingest_commit_reply(Some("a"), None);
        assert!(!accumulator.termination_satisfied(), "an auto-commit's ack");
        accumulator.ingest_commit_reply(Some("b"), Some("someone_else"));
        assert!(!accumulator.termination_satisfied());
        accumulator.ingest_commit_reply(Some("c"), Some(NARILABS_COMMIT_EVENT_ID));
        assert!(
            !accumulator.termination_satisfied(),
            "items b and c are owed"
        );
        accumulator.ingest_partial("c");
        accumulator.ingest_completed("b", "Second.");
        accumulator.ingest_completed("c", "");
        assert!(accumulator.termination_satisfied());
        assert_eq!(accumulator.text(), "First. Second.");
    }

    /// Events for two items interleave: the later item's partial and final
    /// text arrive before the earlier item's acknowledgement. Speech order is
    /// commit order, not arrival order.
    #[test]
    fn items_join_in_commit_order_whatever_order_their_events_arrive() {
        let mut accumulator = NarilabsTranscriptAccumulator::default();
        accumulator.mark_commit_sent();
        accumulator.ingest_partial("b");
        accumulator.ingest_completed("b", "Second.");
        accumulator.ingest_completed("a", "First.");
        accumulator.ingest_commit_reply(Some("a"), None);
        accumulator.ingest_commit_reply(Some("b"), Some(NARILABS_COMMIT_EVENT_ID));
        assert!(accumulator.termination_satisfied());
        assert_eq!(accumulator.text(), "First. Second.");
    }

    #[test]
    fn an_endpoint_override_must_be_loopback() {
        assert!(narilabs_override_url("ws://127.0.0.1:9/v1/realtime").is_ok());
        assert!(narilabs_override_url("ws://localhost:9/v1/realtime").is_ok());
        assert!(narilabs_override_url("wss://[::1]:9/v1/realtime").is_ok());
        for url in [
            NARILABS_DEFAULT_URL,
            "wss://attacker.example/v1/realtime",
            "wss://localhost.attacker.example/v1/realtime",
            "https://10.0.0.1/v1/realtime",
        ] {
            assert!(narilabs_override_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn language_maps_by_primary_subtag_and_unknown_auto_detects() {
        assert_eq!(narilabs_language("en-US"), Some("en"));
        assert_eq!(narilabs_language("pt_BR"), Some("pt"));
        assert_eq!(narilabs_language("FIL"), Some("fil"));
        assert_eq!(narilabs_language("auto"), None);
        assert_eq!(narilabs_language(""), None);
    }

    #[test]
    fn configure_omits_a_blank_prompt_and_sends_a_null_language() {
        let value: serde_json::Value =
            serde_json::from_str(&narilabs_session_configure(None, "  ")).unwrap();
        assert_eq!(value["session"]["model"], NARILABS_MODEL);
        assert!(value["session"]["language"].is_null());
        assert!(value["session"]["turn_detection"].is_null());
        assert!(value["session"].get("prompt").is_none());
    }

    #[test]
    fn streaming_url_requires_wss_off_loopback() {
        assert!(narilabs_streaming_url(NARILABS_DEFAULT_URL).is_ok());
        assert!(narilabs_streaming_url("ws://127.0.0.1:9/v1/realtime").is_ok());
        assert!(narilabs_streaming_url("ws://api.narilabs.com/v1/realtime").is_err());
        assert!(narilabs_streaming_url("wss://user:pw@api.narilabs.com/v1/realtime").is_err());
    }
}
