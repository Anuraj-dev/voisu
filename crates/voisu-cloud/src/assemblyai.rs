// AssemblyAI transcript provider: Universal Streaming v3 realtime
// transcription, plus the begin-and-terminate key probe.
//
// Opt-in for testing. While `transcriber = "assemblyai"`, the daemon runs this
// provider alone in place of Groq and Deepgram. The stream shape mirrors
// `narilabs.rs`: one I/O task per Recording, adopted by the cleanup supervisor
// on drop, redialed only before any audio was delivered.
//
// AssemblyAI bills by session time and caps concurrent sessions, so every
// path out of a session that got past `Begin` (success, server error,
// cancellation, deadline, owner drop, daemon shutdown) sends `Terminate` and
// closes the websocket with a handshake. No socket outlives its Recording.

use super::*;

/// The one AssemblyAI streaming model Voisu requests.
pub const ASSEMBLYAI_MODEL: &str = "assemblyai-stt-3-7-realtime";

const ASSEMBLYAI_DEFAULT_URL: &str = "wss://streaming.assemblyai.com/v3/ws";

/// 100 ms of 16 kHz s16le mono per binary frame; AssemblyAI asks for 50-100 ms.
const ASSEMBLYAI_FRAME_BYTES: usize = 3_200;

/// The shortest frame AssemblyAI accepts (50 ms). A shorter final remainder is
/// padded with silence up to it.
const ASSEMBLYAI_MIN_FRAME_BYTES: usize = 1_600;

/// AssemblyAI documents at most 100 key terms of at most 50 characters each.
const ASSEMBLYAI_MAX_KEYTERMS: usize = 100;
const ASSEMBLYAI_MAX_KEYTERM_CHARS: usize = 50;

/// Redials cover only failed dials and connections lost before any audio was
/// delivered. A session has no resume, so a drop after audio fails visibly.
const ASSEMBLYAI_RECONNECT_ATTEMPTS: usize = 2;
const ASSEMBLYAI_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);

/// One short retry after a concurrent-session rejection, before any audio.
const ASSEMBLYAI_CONCURRENCY_RETRY_BACKOFF: Duration = Duration::from_millis(500);

/// Whole-handshake bound (DNS, TCP, TLS, websocket upgrade) for one dial.
const ASSEMBLYAI_CONNECT_DEADLINE: Duration = Duration::from_secs(5);

/// Bound on the `Begin` message after the upgrade.
const ASSEMBLYAI_BEGIN_DEADLINE: Duration = Duration::from_secs(5);

/// After `Terminate` at the end of a Recording, bound on `Termination` (every
/// final turn flushed). Past it the provider fails visibly.
const ASSEMBLYAI_CLOSE_GRACE: Duration = Duration::from_secs(10);

/// On cancellation or failure, bound on `Termination` before closing anyway.
const ASSEMBLYAI_TERMINATE_GRACE: Duration = Duration::from_secs(2);

/// Bound on the server's reply to our websocket Close frame.
const ASSEMBLYAI_CLOSE_HANDSHAKE: Duration = Duration::from_secs(1);

/// Whole key-probe budget: dial, `Begin`, `Terminate`, `Termination`.
const ASSEMBLYAI_PROBE_DEADLINE: Duration = Duration::from_secs(8);

const ASSEMBLYAI_CANCEL_POLL: Duration = Duration::from_millis(100);

/// The websocket close code (policy violation) AssemblyAI uses to refuse a
/// connection, including over the concurrent-session cap.
const ASSEMBLYAI_POLICY_CLOSE: u16 = 1008;

const ASSEMBLYAI_KEY_FIX: &str = "AssemblyAI rejected the key; run: voisu key set assemblyai";
const ASSEMBLYAI_CONCURRENCY_MESSAGE: &str =
    "AssemblyAI is at its concurrent-session limit; try again shortly";

pub struct AssemblyAiProvider {
    host: Arc<dyn CloudHost>,
    /// Dictionary terms for `keyterms_prompt`.
    keyterms: Vec<String>,
}

impl AssemblyAiProvider {
    pub fn with_keyterms(host: impl CloudHost, keyterms: Vec<String>) -> Self {
        Self {
            host: Arc::new(host),
            keyterms,
        }
    }
}

impl TranscriptProvider for AssemblyAiProvider {
    fn start(&mut self, _recording_id: u64) -> Result<Box<dyn ProviderStream>, BoundaryError> {
        let credential = self.host.load_credential(Provider::AssemblyAi)?;
        let url = assemblyai_streaming_url(&assemblyai_base_url(), &self.keyterms)?;
        Ok(Box::new(AssemblyAiStream::connect(
            url,
            credential,
            AssemblyAiTimings::default(),
            self.host.cleanup().clone(),
        )))
    }
}

fn assemblyai_base_url() -> String {
    std::env::var("VOISU_ASSEMBLYAI_STREAMING_URL")
        .unwrap_or_else(|_| ASSEMBLYAI_DEFAULT_URL.to_owned())
}

/// The streaming URL with Voisu's query: raw 16 kHz s16le, the pinned model,
/// formatted turns, and the dictionary as `keyterms_prompt` (a JSON array,
/// omitted when empty). `wss`, or plaintext `ws` on loopback only.
pub fn assemblyai_streaming_url(base: &str, keyterms: &[String]) -> Result<String, BoundaryError> {
    let invalid = || {
        BoundaryError::new(
            BoundaryKind::Provider,
            "AssemblyAI endpoint must use WSS except on loopback",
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
    let mut url = url::Url::parse(&normalized).map_err(|_| invalid())?;
    if !endpoint_authority_is_allowed(&url) {
        return Err(invalid());
    }
    match url.scheme() {
        "wss" => {}
        "ws" if parsed_host_is_loopback(&url) => {}
        _ => return Err(invalid()),
    }
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("sample_rate", "16000")
            .append_pair("encoding", "pcm_s16le")
            .append_pair("speech_model", ASSEMBLYAI_MODEL)
            .append_pair("format_turns", "true");
        let keyterms = assemblyai_keyterms(keyterms);
        if !keyterms.is_empty() {
            query.append_pair(
                "keyterms_prompt",
                &serde_json::Value::from(keyterms).to_string(),
            );
        }
    }
    Ok(url.into())
}

/// The dictionary terms AssemblyAI accepts, in order: non-blank, at most 50
/// characters, at most 100 of them.
fn assemblyai_keyterms(terms: &[String]) -> Vec<String> {
    terms
        .iter()
        .map(|term| term.trim())
        .filter(|term| !term.is_empty() && term.chars().count() <= ASSEMBLYAI_MAX_KEYTERM_CHARS)
        .take(ASSEMBLYAI_MAX_KEYTERMS)
        .map(str::to_owned)
        .collect()
}

const ASSEMBLYAI_FORCE_ENDPOINT: &str = r#"{"type":"ForceEndpoint"}"#;
const ASSEMBLYAI_TERMINATE: &str = r#"{"type":"Terminate"}"#;

/// Final turns by `turn_order`. With `format_turns`, each end of turn arrives
/// unformatted and then formatted; the formatted text wins whatever the order.
#[derive(Default)]
pub(super) struct AssemblyAiTurns {
    finals: std::collections::BTreeMap<u64, (String, bool)>,
}

impl AssemblyAiTurns {
    pub(super) fn ingest(&mut self, order: u64, text: &str, end_of_turn: bool, formatted: bool) {
        if !end_of_turn {
            return;
        }
        if self
            .finals
            .get(&order)
            .is_some_and(|(_, kept_formatted)| *kept_formatted && !formatted)
        {
            return;
        }
        self.finals
            .insert(order, (text.trim().to_owned(), formatted));
    }

    pub(super) fn text(&self) -> String {
        self.finals
            .values()
            .map(|(text, _)| text.as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// One parsed server message.
#[derive(Debug, PartialEq)]
pub(super) enum AssemblyAiEvent {
    /// `configuration.model` (or `speech_model`) when the server reports it.
    Begin {
        model: Option<String>,
    },
    Turn {
        order: u64,
        text: String,
        end_of_turn: bool,
        formatted: bool,
    },
    Termination,
    Error {
        code: Option<i64>,
        message: String,
    },
    Other,
}

/// Parses one inbound text frame. Non-JSON, and a `Turn` missing the fields
/// Voisu relies on, are fatal. Unknown types are tolerated.
pub(super) fn parse_assemblyai_message(text: &str) -> Result<AssemblyAiEvent, BoundaryError> {
    let malformed = || {
        BoundaryError::new(
            BoundaryKind::Provider,
            "AssemblyAI sent a malformed streaming message",
        )
    };
    let message = serde_json::from_str::<serde_json::Value>(text).map_err(|_| malformed())?;
    let kind = message.get("type").and_then(serde_json::Value::as_str);
    Ok(match kind {
        Some("Begin") => AssemblyAiEvent::Begin {
            model: ["/configuration/model", "/configuration/speech_model"]
                .iter()
                .find_map(|pointer| message.pointer(pointer)?.as_str())
                .map(str::to_owned),
        },
        Some("Turn") => AssemblyAiEvent::Turn {
            order: message
                .get("turn_order")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(malformed)?,
            text: message
                .get("transcript")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(malformed)?
                .to_owned(),
            end_of_turn: message
                .get("end_of_turn")
                .and_then(serde_json::Value::as_bool)
                .ok_or_else(malformed)?,
            formatted: message
                .get("turn_is_formatted")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        },
        Some("Termination") => AssemblyAiEvent::Termination,
        Some("Error") => AssemblyAiEvent::Error {
            code: message
                .get("error_code")
                .and_then(serde_json::Value::as_i64),
            message: message
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        },
        _ if message.get("error").is_some() => AssemblyAiEvent::Error {
            code: message
                .get("error_code")
                .and_then(serde_json::Value::as_i64),
            message: message
                .get("error")
                .map(|error| {
                    error
                        .as_str()
                        .map_or_else(|| error.to_string(), str::to_owned)
                })
                .unwrap_or_default(),
        },
        _ => AssemblyAiEvent::Other,
    })
}

/// How a refusal (an `Error` event or a close frame) reads.
#[derive(Debug, PartialEq)]
enum AssemblyAiRefusal {
    Concurrency,
    InvalidKey,
    Insufficient,
    Other,
}

fn classify_refusal(code: Option<i64>, message: &str) -> AssemblyAiRefusal {
    let message = message.to_ascii_lowercase();
    if message.contains("concurrent") || message.contains("too many") {
        AssemblyAiRefusal::Concurrency
    } else if message.contains("balance") || message.contains("insufficient") {
        AssemblyAiRefusal::Insufficient
    } else if code == Some(i64::from(ASSEMBLYAI_POLICY_CLOSE))
        || code == Some(4001)
        || message.contains("unauthorized")
        || message.contains("api key")
    {
        AssemblyAiRefusal::InvalidKey
    } else {
        AssemblyAiRefusal::Other
    }
}

fn refusal_error(code: Option<i64>, message: &str) -> BoundaryError {
    let error = BoundaryError::new(
        BoundaryKind::Provider,
        format!(
            "AssemblyAI reported {}",
            code.map_or_else(|| "an error".to_owned(), |code| format!("error {code}"))
        ),
    );
    match classify_refusal(code, message) {
        AssemblyAiRefusal::Concurrency => error.with_public_message(ASSEMBLYAI_CONCURRENCY_MESSAGE),
        AssemblyAiRefusal::InvalidKey => error.with_public_message(ASSEMBLYAI_KEY_FIX),
        AssemblyAiRefusal::Insufficient => {
            error.with_public_message("AssemblyAI is out of account balance")
        }
        AssemblyAiRefusal::Other => error,
    }
}

/// Frames the stream owner hands to the I/O task: raw PCM (framed by the task)
/// and the end of input.
pub(super) enum AssemblyAiOutbound {
    Audio(Vec<u8>),
    End,
}

/// Deadlines one stream runs under; tests shorten them.
#[derive(Clone, Copy)]
pub(super) struct AssemblyAiTimings {
    pub(super) begin: Duration,
    pub(super) close_grace: Duration,
    pub(super) terminate_grace: Duration,
    pub(super) concurrency_retry: Duration,
}

impl Default for AssemblyAiTimings {
    fn default() -> Self {
        Self {
            begin: ASSEMBLYAI_BEGIN_DEADLINE,
            close_grace: ASSEMBLYAI_CLOSE_GRACE,
            terminate_grace: ASSEMBLYAI_TERMINATE_GRACE,
            concurrency_retry: ASSEMBLYAI_CONCURRENCY_RETRY_BACKOFF,
        }
    }
}

type AssemblyAiSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type AssemblyAiSink =
    futures_util::stream::SplitSink<AssemblyAiSocket, tokio_tungstenite::tungstenite::Message>;
type AssemblyAiReader = futures_util::stream::SplitStream<AssemblyAiSocket>;

pub(super) struct AssemblyAiStream {
    outbound: Option<tokio::sync::mpsc::UnboundedSender<AssemblyAiOutbound>>,
    streamed_bytes: usize,
    /// The single websocket I/O task, in a deque so `Drop` hands it to the
    /// cleanup supervisor (await, never abort): an aborted task would skip
    /// `Terminate` and leave a billed session open.
    io_tasks: VecDeque<tokio::task::JoinHandle<Result<(), BoundaryError>>>,
    turns: Arc<Mutex<AssemblyAiTurns>>,
    cancel: Arc<CancelRegistry>,
    reaper: CleanupSupervisor,
}

impl AssemblyAiStream {
    /// Spawns the I/O task for one Recording. Must be called on the runtime;
    /// connect and `Begin` failures surface through `complete()`/`abort()`.
    pub(super) fn connect(
        url: String,
        credential: Credential,
        timings: AssemblyAiTimings,
        reaper: CleanupSupervisor,
    ) -> Self {
        let (outbound_tx, outbound_rx) = tokio::sync::mpsc::unbounded_channel();
        let turns = Arc::new(Mutex::new(AssemblyAiTurns::default()));
        let cancel = CancelRegistry::new();
        let io_task = tokio::spawn(assemblyai_sessions(
            AssemblyAiSession {
                url,
                credential,
                timings,
            },
            outbound_rx,
            Arc::clone(&turns),
            Arc::clone(&cancel),
        ));
        Self {
            outbound: Some(outbound_tx),
            streamed_bytes: 0,
            io_tasks: VecDeque::from([io_task]),
            turns,
            cancel,
            reaper,
        }
    }
}

impl Drop for AssemblyAiStream {
    fn drop(&mut self) {
        // Cancellation is cooperative: the task still terminates the session
        // and closes the socket, bounded by the terminate grace.
        self.cancel.cancel();
        self.reaper.adopt(std::mem::take(&mut self.io_tasks));
    }
}

impl ProviderStream for AssemblyAiStream {
    fn provider(&self) -> Provider {
        Provider::AssemblyAi
    }

    fn send_audio(&mut self, chunk: AudioChunk) -> BoundaryFuture<'_, ()> {
        Box::pin(async move {
            self.streamed_bytes = self.streamed_bytes.saturating_add(chunk.0.len());
            let outbound = self.outbound.as_ref().ok_or_else(|| {
                BoundaryError::new(
                    BoundaryKind::Provider,
                    "AssemblyAI stream already completed",
                )
            })?;
            // A closed channel means the I/O task already failed; its stored
            // error surfaces through `complete()`.
            let _ = outbound.send(AssemblyAiOutbound::Audio(chunk.0));
            Ok(())
        })
    }

    fn abort(mut self: Box<Self>) -> BoundaryFuture<'static, ()> {
        Box::pin(async move {
            self.cancel.cancel();
            let mut stored_failure = Ok(());
            while let Some(io_task) = self.io_tasks.front_mut() {
                let joined = io_task.await;
                self.io_tasks.pop_front();
                if let Ok(Err(error)) = joined {
                    stored_failure = Err(error);
                }
            }
            stored_failure
        })
    }

    fn complete(&mut self, audio: CapturedAudio) -> BoundaryFuture<'_, SourceTranscript> {
        Box::pin(async move {
            let pcm = audio.pcm_s16le_mono_16khz();
            if self.streamed_bytes > pcm.len() {
                return Err(BoundaryError::new(
                    BoundaryKind::Provider,
                    "AssemblyAI stream exceeded the finalized Recording",
                ));
            }
            if let Some(outbound) = self.outbound.take() {
                let tail = &pcm[self.streamed_bytes..];
                if !tail.is_empty() {
                    let _ = outbound.send(AssemblyAiOutbound::Audio(tail.to_vec()));
                }
                let _ = outbound.send(AssemblyAiOutbound::End);
            }
            // Await without removing the handle first, so a dropped completion
            // future leaves it for `abort()` or the supervisor.
            while let Some(io_task) = self.io_tasks.front_mut() {
                let joined = io_task.await;
                self.io_tasks.pop_front();
                joined.map_err(|_| {
                    BoundaryError::new(BoundaryKind::Provider, "AssemblyAI streaming task failed")
                })??;
            }
            Ok(SourceTranscript {
                provider: Provider::AssemblyAi,
                text: self
                    .turns
                    .lock()
                    .expect("AssemblyAI turns mutex poisoned")
                    .text(),
            })
        })
    }
}

struct AssemblyAiSession {
    url: String,
    credential: Credential,
    timings: AssemblyAiTimings,
}

/// What one connection ended with.
enum AssemblyAiConnectionEnd {
    /// Terminated and closed, owner gone, or cancelled.
    Finished,
    /// The transport dropped; a redial is safe only before any audio.
    Lost,
    /// Refused over the concurrent-session cap before `Begin`.
    Concurrency(BoundaryError),
}

/// Per-Recording state that survives a redial.
#[derive(Default)]
struct AssemblyAiPending {
    /// PCM not yet sent, framed on the way out.
    audio: Vec<u8>,
    /// The owner asked for the end of input.
    end_requested: bool,
    audio_delivered: bool,
}

async fn assemblyai_sessions(
    session: AssemblyAiSession,
    mut outbound: tokio::sync::mpsc::UnboundedReceiver<AssemblyAiOutbound>,
    turns: Arc<Mutex<AssemblyAiTurns>>,
    cancel: Arc<CancelRegistry>,
) -> Result<(), BoundaryError> {
    let mut reconnects_left = ASSEMBLYAI_RECONNECT_ATTEMPTS;
    let mut concurrency_retry_left = true;
    let mut pending = AssemblyAiPending::default();
    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let socket = match assemblyai_connect_cancellable(
            &session.url,
            &session.credential,
            &cancel,
        )
        .await
        {
            Ok(socket) => socket,
            Err(error) => {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                if reconnects_left == 0 || error.public_message() == ASSEMBLYAI_KEY_FIX {
                    return Err(error);
                }
                reconnects_left -= 1;
                tokio::time::sleep(ASSEMBLYAI_RECONNECT_BACKOFF).await;
                continue;
            }
        };
        match drive_assemblyai_connection(
            socket,
            &session,
            &mut outbound,
            &mut pending,
            &turns,
            &cancel,
        )
        .await?
        {
            AssemblyAiConnectionEnd::Finished => return Ok(()),
            AssemblyAiConnectionEnd::Lost => {
                // Audio the dropped socket accepted cannot be replayed: a
                // redial would return a Transcript with a silent gap.
                if pending.audio_delivered || reconnects_left == 0 {
                    return Err(BoundaryError::new(
                        BoundaryKind::Provider,
                        "AssemblyAI streaming connection lost",
                    ));
                }
                reconnects_left -= 1;
                tokio::time::sleep(ASSEMBLYAI_RECONNECT_BACKOFF).await;
            }
            AssemblyAiConnectionEnd::Concurrency(error) => {
                if pending.audio_delivered || !concurrency_retry_left {
                    return Err(error);
                }
                concurrency_retry_left = false;
                tokio::time::sleep(session.timings.concurrency_retry).await;
            }
        }
    }
}

fn assemblyai_request(
    url: &str,
    credential: &Credential,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, BoundaryError> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let mut request = url.into_client_request().map_err(|_| {
        BoundaryError::new(
            BoundaryKind::Provider,
            "AssemblyAI streaming URL is invalid",
        )
    })?;
    // AssemblyAI takes the raw key, with no `Bearer` prefix.
    request.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
        credential.expose_to_boundary().parse().map_err(|_| {
            BoundaryError::new(
                BoundaryKind::Provider,
                "AssemblyAI credential is not header-safe",
            )
        })?,
    );
    Ok(request)
}

/// Dials with a bounded handshake that also observes cancellation.
async fn assemblyai_connect_cancellable(
    url: &str,
    credential: &Credential,
    cancel: &CancelRegistry,
) -> Result<AssemblyAiSocket, BoundaryError> {
    let connect = tokio_tungstenite::connect_async(assemblyai_request(url, credential)?);
    tokio::pin!(connect);
    let deadline = tokio::time::sleep(ASSEMBLYAI_CONNECT_DEADLINE);
    tokio::pin!(deadline);
    let mut ticks = tokio::time::interval(ASSEMBLYAI_CANCEL_POLL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            result = &mut connect => {
                let (socket, _response) = result.map_err(|error| match error {
                    tokio_tungstenite::tungstenite::Error::Http(response)
                        if matches!(response.status().as_u16(), 401 | 403) =>
                    {
                        BoundaryError::new(BoundaryKind::Provider, "AssemblyAI rejected the key")
                            .with_public_message(ASSEMBLYAI_KEY_FIX)
                    }
                    _ => BoundaryError::new(BoundaryKind::Provider, "AssemblyAI websocket connect failed"),
                })?;
                return Ok(socket);
            }
            _ = &mut deadline => {
                return Err(BoundaryError::new(
                    BoundaryKind::Provider,
                    "AssemblyAI websocket connect deadline elapsed",
                ));
            }
            _ = ticks.tick() => {
                if cancel.is_cancelled() {
                    return Err(BoundaryError::new(
                        BoundaryKind::Provider,
                        "AssemblyAI websocket connect cancelled",
                    ));
                }
            }
        }
    }
}

/// A close frame's code and reason, as an `Error` event would carry them.
fn close_refusal(
    frame: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame<'_>>,
) -> Option<(i64, String)> {
    let frame = frame?;
    let code = u16::from(frame.code);
    (code == ASSEMBLYAI_POLICY_CLOSE || code >= 4000)
        .then(|| (i64::from(code), frame.reason.to_string()))
}

/// Sends `Terminate` unless it already went out, waits (bounded) for
/// `Termination`, then closes the websocket with a handshake. Best effort:
/// on a dead socket every step fails fast. Returns whether `Termination`
/// arrived.
async fn terminate_and_close(
    sink: &mut AssemblyAiSink,
    stream: &mut AssemblyAiReader,
    terminate_sent: bool,
    grace: Duration,
) -> bool {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let mut terminated = false;
    let sent = terminate_sent
        || sink
            .send(Message::Text(ASSEMBLYAI_TERMINATE.to_owned()))
            .await
            .is_ok();
    if sent {
        let _ = tokio::time::timeout(grace, async {
            while let Some(Ok(message)) = stream.next().await {
                match message {
                    Message::Text(text) => {
                        if matches!(
                            parse_assemblyai_message(&text),
                            Ok(AssemblyAiEvent::Termination)
                        ) {
                            terminated = true;
                            return;
                        }
                    }
                    Message::Close(_) => return,
                    _ => {}
                }
            }
        })
        .await;
    }
    close_handshake(sink, stream).await;
    terminated
}

/// Sends a Close frame and waits briefly for the server's reply.
async fn close_handshake(sink: &mut AssemblyAiSink, stream: &mut AssemblyAiReader) {
    use futures_util::{SinkExt, StreamExt};
    let _ = sink.close().await;
    let _ = tokio::time::timeout(ASSEMBLYAI_CLOSE_HANDSHAKE, async {
        while let Some(Ok(_)) = stream.next().await {}
    })
    .await;
}

/// Drives one connection. Waits (bounded) for `Begin` and checks its model
/// before any audio goes out; then streams binary frames and, at the end of
/// input, sends `ForceEndpoint` and `Terminate` and drains until
/// `Termination`. Every exit after `Begin` terminates and closes the session.
async fn drive_assemblyai_connection(
    socket: AssemblyAiSocket,
    session: &AssemblyAiSession,
    outbound: &mut tokio::sync::mpsc::UnboundedReceiver<AssemblyAiOutbound>,
    pending: &mut AssemblyAiPending,
    turns: &Arc<Mutex<AssemblyAiTurns>>,
    cancel: &CancelRegistry,
) -> Result<AssemblyAiConnectionEnd, BoundaryError> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let (mut sink, mut stream) = socket.split();
    let mut ticks = tokio::time::interval(ASSEMBLYAI_CANCEL_POLL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let timings = session.timings;

    // Before `Begin` there is no session to terminate.
    let begin_deadline = tokio::time::Instant::now() + timings.begin;
    let refused = |code: Option<i64>, message: &str| {
        let error = refusal_error(code, message);
        if classify_refusal(code, message) == AssemblyAiRefusal::Concurrency {
            Ok(AssemblyAiConnectionEnd::Concurrency(error))
        } else {
            Err(error)
        }
    };
    loop {
        tokio::select! {
            incoming = stream.next() => match incoming {
                Some(Ok(Message::Text(text))) => match parse_assemblyai_message(&text)? {
                    AssemblyAiEvent::Begin { model } => {
                        match model.as_deref() {
                            Some(ASSEMBLYAI_MODEL) => {}
                            Some(other) => {
                                terminate_and_close(&mut sink, &mut stream, false, timings.terminate_grace).await;
                                return Err(BoundaryError::new(
                                    BoundaryKind::Provider,
                                    format!("AssemblyAI started model {other}, not {ASSEMBLYAI_MODEL}"),
                                ));
                            }
                            None => {
                                // Not `eprintln!`: a failed stderr write must
                                // not panic the task that owes `Terminate`.
                                use std::io::Write as _;
                                let _ = writeln!(
                                    std::io::stderr(),
                                    "AssemblyAI Begin did not name its model; expected {ASSEMBLYAI_MODEL}"
                                );
                            }
                        }
                        break;
                    }
                    AssemblyAiEvent::Error { code, message } => {
                        close_handshake(&mut sink, &mut stream).await;
                        return refused(code, &message);
                    }
                    _ => {}
                },
                Some(Ok(Message::Close(frame))) => {
                    if let Some((code, reason)) = close_refusal(frame.as_ref()) {
                        return refused(Some(code), &reason);
                    }
                    return Ok(AssemblyAiConnectionEnd::Lost);
                }
                None | Some(Err(_)) => return Ok(AssemblyAiConnectionEnd::Lost),
                Some(Ok(_)) => {}
            },
            _ = ticks.tick() => {
                if cancel.is_cancelled() {
                    close_handshake(&mut sink, &mut stream).await;
                    return Ok(AssemblyAiConnectionEnd::Finished);
                }
                if tokio::time::Instant::now() >= begin_deadline {
                    close_handshake(&mut sink, &mut stream).await;
                    return Err(BoundaryError::new(
                        BoundaryKind::Provider,
                        "AssemblyAI did not begin the session",
                    ));
                }
            }
        }
    }

    // Past `Begin`: a session is open and billed until terminated.
    let mut draining_deadline: Option<tokio::time::Instant> = None;
    loop {
        // Send every whole frame owed, and at the end of input the remainder
        // (padded to the shortest accepted frame) and the end messages.
        if draining_deadline.is_none() {
            let flush_all = pending.end_requested;
            while pending.audio.len() >= ASSEMBLYAI_FRAME_BYTES
                || (flush_all && !pending.audio.is_empty())
            {
                let take = pending.audio.len().min(ASSEMBLYAI_FRAME_BYTES);
                let mut frame = pending.audio[..take].to_vec();
                if frame.len() < ASSEMBLYAI_MIN_FRAME_BYTES {
                    frame.resize(ASSEMBLYAI_MIN_FRAME_BYTES, 0);
                }
                if sink.send(Message::Binary(frame)).await.is_err() {
                    return Ok(AssemblyAiConnectionEnd::Lost);
                }
                pending.audio.drain(..take);
                pending.audio_delivered = true;
            }
            if pending.end_requested {
                for message in [ASSEMBLYAI_FORCE_ENDPOINT, ASSEMBLYAI_TERMINATE] {
                    if sink.send(Message::Text(message.to_owned())).await.is_err() {
                        return Ok(AssemblyAiConnectionEnd::Lost);
                    }
                }
                draining_deadline = Some(tokio::time::Instant::now() + timings.close_grace);
            }
        }
        tokio::select! {
            frame = outbound.recv(), if draining_deadline.is_none() => match frame {
                Some(AssemblyAiOutbound::Audio(pcm)) => pending.audio.extend(pcm),
                Some(AssemblyAiOutbound::End) => pending.end_requested = true,
                None => {
                    // Owner dropped without `complete()`.
                    terminate_and_close(&mut sink, &mut stream, false, timings.terminate_grace).await;
                    return Ok(AssemblyAiConnectionEnd::Finished);
                }
            },
            incoming = stream.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let event = match parse_assemblyai_message(&text) {
                        Ok(event) => event,
                        Err(error) => {
                            terminate_and_close(&mut sink, &mut stream, draining_deadline.is_some(), timings.terminate_grace).await;
                            return Err(error);
                        }
                    };
                    match event {
                        AssemblyAiEvent::Turn { order, text, end_of_turn, formatted } => {
                            turns
                                .lock()
                                .expect("AssemblyAI turns mutex poisoned")
                                .ingest(order, &text, end_of_turn, formatted);
                        }
                        AssemblyAiEvent::Termination => {
                            close_handshake(&mut sink, &mut stream).await;
                            if draining_deadline.is_some() {
                                return Ok(AssemblyAiConnectionEnd::Finished);
                            }
                            return Err(BoundaryError::new(
                                BoundaryKind::Provider,
                                "AssemblyAI ended the session before the Recording did",
                            ));
                        }
                        AssemblyAiEvent::Error { code, message } => {
                            terminate_and_close(&mut sink, &mut stream, draining_deadline.is_some(), timings.terminate_grace).await;
                            return Err(refusal_error(code, &message));
                        }
                        AssemblyAiEvent::Begin { .. } | AssemblyAiEvent::Other => {}
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    if let Some((code, reason)) = close_refusal(frame.as_ref()) {
                        return Err(refusal_error(Some(code), &reason));
                    }
                    if draining_deadline.is_none() {
                        return Ok(AssemblyAiConnectionEnd::Lost);
                    }
                    return Err(BoundaryError::new(
                        BoundaryKind::Provider,
                        "AssemblyAI closed before the final transcript",
                    ));
                }
                None | Some(Err(_)) => {
                    if draining_deadline.is_none() {
                        return Ok(AssemblyAiConnectionEnd::Lost);
                    }
                    return Err(BoundaryError::new(
                        BoundaryKind::Provider,
                        "AssemblyAI closed before the final transcript",
                    ));
                }
                Some(Ok(_)) => {}
            },
            _ = ticks.tick() => {
                if cancel.is_cancelled() {
                    terminate_and_close(&mut sink, &mut stream, draining_deadline.is_some(), timings.terminate_grace).await;
                    return Ok(AssemblyAiConnectionEnd::Finished);
                }
                if draining_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                    close_handshake(&mut sink, &mut stream).await;
                    return Err(BoundaryError::new(
                        BoundaryKind::Provider,
                        "AssemblyAI did not finish the transcript within the close grace",
                    ));
                }
            }
        }
    }
}

/// Key probe: dial, wait for `Begin`, `Terminate`, wait for `Termination`,
/// close. No audio is ever sent. Transport trouble is `Unreachable`, never a
/// wrong-key verdict.
pub async fn assemblyai_key_status(credential: Credential) -> ProviderKeyStatus {
    let Ok(url) = assemblyai_streaming_url(&assemblyai_base_url(), &[]) else {
        return ProviderKeyStatus::Unreachable;
    };
    tokio::time::timeout(
        ASSEMBLYAI_PROBE_DEADLINE,
        assemblyai_probe(&url, &credential),
    )
    .await
    .unwrap_or(ProviderKeyStatus::Unreachable)
}

pub(super) async fn assemblyai_probe(url: &str, credential: &Credential) -> ProviderKeyStatus {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::{Error, Message};

    let Ok(request) = assemblyai_request(url, credential) else {
        return ProviderKeyStatus::InvalidKey;
    };
    let socket = match tokio_tungstenite::connect_async(request).await {
        Ok((socket, _response)) => socket,
        Err(Error::Http(response)) => {
            return match response.status().as_u16() {
                402 => ProviderKeyStatus::QuotaExhausted,
                429 => ProviderKeyStatus::RateLimited,
                status => ProviderKeyStatus::classify(status, false),
            };
        }
        Err(_) => return ProviderKeyStatus::Unreachable,
    };
    let (mut sink, mut stream) = socket.split();
    let refusal_status = |code: Option<i64>, message: &str| match classify_refusal(code, message) {
        AssemblyAiRefusal::Concurrency => ProviderKeyStatus::RateLimited,
        AssemblyAiRefusal::InvalidKey => ProviderKeyStatus::InvalidKey,
        AssemblyAiRefusal::Insufficient => ProviderKeyStatus::QuotaExhausted,
        AssemblyAiRefusal::Other => ProviderKeyStatus::Unreachable,
    };
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => match parse_assemblyai_message(&text) {
                Ok(AssemblyAiEvent::Begin { .. }) => {
                    terminate_and_close(&mut sink, &mut stream, false, ASSEMBLYAI_TERMINATE_GRACE)
                        .await;
                    return ProviderKeyStatus::Valid;
                }
                Ok(AssemblyAiEvent::Error { code, message }) => {
                    close_handshake(&mut sink, &mut stream).await;
                    return refusal_status(code, &message);
                }
                Ok(_) => {}
                Err(_) => {
                    close_handshake(&mut sink, &mut stream).await;
                    return ProviderKeyStatus::Unreachable;
                }
            },
            Some(Ok(Message::Close(frame))) => {
                return close_refusal(frame.as_ref())
                    .map_or(ProviderKeyStatus::Unreachable, |(code, reason)| {
                        refusal_status(Some(code), &reason)
                    });
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return ProviderKeyStatus::Unreachable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    type ServerSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn mock_listener() -> (tokio::net::TcpListener, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/v3/ws", listener.local_addr().unwrap());
        (listener, url)
    }

    fn timings() -> AssemblyAiTimings {
        AssemblyAiTimings {
            begin: Duration::from_secs(2),
            close_grace: Duration::from_secs(3),
            terminate_grace: Duration::from_millis(500),
            concurrency_retry: Duration::from_millis(50),
        }
    }

    fn test_stream(url: &str, reaper: &CleanupSupervisor) -> AssemblyAiStream {
        AssemblyAiStream::connect(
            assemblyai_streaming_url(url, &["Voisu".to_owned(), "Hyprland".to_owned()])
                .expect("test endpoint is loopback"),
            Credential::new("test-key".to_owned()).expect("valid test credential"),
            timings(),
            reaper.clone(),
        )
    }

    /// What the server saw on one connection.
    #[derive(Debug, Default)]
    struct Seen {
        authorization: String,
        query: String,
        audio: Vec<u8>,
        frame_sizes: Vec<usize>,
        /// Text messages from the client, in order (`ForceEndpoint`, ...).
        texts: Vec<String>,
        /// The client sent a websocket Close frame.
        closed_cleanly: bool,
    }

    #[allow(clippy::result_large_err)]
    async fn accept(listener: &tokio::net::TcpListener) -> (ServerSocket, Seen) {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let (tcp, _) = listener.accept().await.unwrap();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let capture = Arc::clone(&seen);
        let socket = tokio_tungstenite::accept_hdr_async(
            tcp,
            move |request: &Request, response: Response| {
                let mut seen = capture.lock().unwrap();
                seen.authorization = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                seen.query = request.uri().query().unwrap_or_default().to_owned();
                Ok(response)
            },
        )
        .await
        .unwrap();
        let seen = std::mem::take(&mut *seen.lock().unwrap());
        (socket, seen)
    }

    async fn send(socket: &mut ServerSocket, value: serde_json::Value) {
        socket.send(Message::Text(value.to_string())).await.unwrap();
    }

    fn begin(model: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "Begin",
            "id": "session-1",
            "expires_at": 1_700_000_000,
            "configuration": {"model": model},
        })
    }

    fn turn(order: u64, text: &str, end_of_turn: bool, formatted: bool) -> serde_json::Value {
        serde_json::json!({
            "type": "Turn",
            "turn_order": order,
            "transcript": text,
            "end_of_turn": end_of_turn,
            "turn_is_formatted": formatted,
            "words": [],
        })
    }

    fn termination() -> serde_json::Value {
        serde_json::json!({
            "type": "Termination",
            "audio_duration_seconds": 3,
            "session_duration_seconds": 4,
        })
    }

    /// Reads client frames until the client closes, recording them; calls
    /// `on_text` for each text message so the server can answer.
    async fn serve_until_close<F>(socket: &mut ServerSocket, seen: &mut Seen, mut on_text: F)
    where
        F: FnMut(&str) -> Vec<serde_json::Value>,
    {
        while let Some(message) = socket.next().await {
            match message {
                Ok(Message::Binary(frame)) => {
                    seen.frame_sizes.push(frame.len());
                    seen.audio.extend(frame);
                }
                Ok(Message::Text(text)) => {
                    seen.texts.push(text.clone());
                    for reply in on_text(&text) {
                        if socket.send(Message::Text(reply.to_string())).await.is_err() {
                            return;
                        }
                    }
                }
                Ok(Message::Close(_)) => {
                    seen.closed_cleanly = true;
                    // Let tungstenite answer the close, completing the handshake.
                    while socket.next().await.is_some() {}
                    return;
                }
                Ok(_) => {}
                Err(_) => return,
            }
        }
    }

    fn is_type(text: &str, kind: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(text).is_ok_and(|value| value["type"] == kind)
    }

    #[tokio::test]
    async fn streams_binary_frames_and_joins_formatted_final_turns_in_order() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(async move {
            let (mut socket, mut seen) = accept(&listener).await;
            send(&mut socket, begin(ASSEMBLYAI_MODEL)).await;
            // Turns land while audio streams: a partial, an unformatted end
            // of turn then its formatted copy, and a formatted turn arriving
            // before its unformatted copy.
            for event in [
                turn(0, "hello", false, false),
                turn(0, "hello world", true, false),
                turn(0, "Hello world.", true, true),
                turn(1, "Second turn.", true, true),
                turn(1, "second turn", true, false),
            ] {
                send(&mut socket, event).await;
            }
            let mut terminate_seen = false;
            serve_until_close(&mut socket, &mut seen, |text| {
                if is_type(text, "Terminate") {
                    terminate_seen = true;
                    vec![
                        turn(2, "last words", true, false),
                        turn(2, "Last words.", true, true),
                        termination(),
                    ]
                } else {
                    Vec::new()
                }
            })
            .await;
            assert!(terminate_seen);
            seen
        });

        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, &reaper);
        let mut pcm = Vec::new();
        for chunk in [vec![1u8; 2_000], vec![2u8; 5_000]] {
            pcm.extend_from_slice(&chunk);
            stream.send_audio(AudioChunk(chunk)).await.unwrap();
        }
        pcm.extend_from_slice(&[3u8; 700]);
        let transcript = stream
            .complete(CapturedAudio::new(pcm.clone()))
            .await
            .unwrap();
        assert_eq!(transcript.provider, Provider::AssemblyAi);
        assert_eq!(transcript.text, "Hello world. Second turn. Last words.");

        let seen = server.await.unwrap();
        assert_eq!(seen.authorization, "test-key", "no Bearer prefix");
        let query: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(seen.query.as_bytes())
                .into_owned()
                .collect();
        assert_eq!(query["sample_rate"], "16000");
        assert_eq!(query["encoding"], "pcm_s16le");
        assert_eq!(query["speech_model"], ASSEMBLYAI_MODEL);
        assert_eq!(query["format_turns"], "true");
        assert_eq!(query["keyterms_prompt"], r#"["Voisu","Hyprland"]"#);
        // 7,700 bytes: two 100 ms frames, then the 1,500-byte remainder padded
        // to 50 ms.
        assert_eq!(seen.frame_sizes, [3_200, 3_200, 1_600]);
        assert_eq!(&seen.audio[..pcm.len()], &pcm[..]);
        assert!(seen.audio[pcm.len()..].iter().all(|byte| *byte == 0));
        assert_eq!(
            seen.texts,
            [ASSEMBLYAI_FORCE_ENDPOINT, ASSEMBLYAI_TERMINATE],
            "ForceEndpoint, then Terminate"
        );
        assert!(
            seen.closed_cleanly,
            "the client must close with a handshake"
        );
        drop(stream);
        assert!(reaper.drain(Duration::from_secs(2)).await);
    }

    /// Runs a server that sends `Begin` and records the client until it closes.
    async fn server_recording_terminate(
        listener: tokio::net::TcpListener,
        after_first_audio: Option<serde_json::Value>,
    ) -> Seen {
        let (mut socket, mut seen) = accept(&listener).await;
        send(&mut socket, begin(ASSEMBLYAI_MODEL)).await;
        if let Some(event) = after_first_audio {
            loop {
                match socket.next().await {
                    Some(Ok(Message::Binary(frame))) => {
                        seen.audio.extend(frame);
                        break;
                    }
                    Some(Ok(_)) => {}
                    _ => return seen,
                }
            }
            send(&mut socket, event).await;
        }
        serve_until_close(&mut socket, &mut seen, |text| {
            if is_type(text, "Terminate") {
                vec![termination()]
            } else {
                Vec::new()
            }
        })
        .await;
        seen
    }

    #[tokio::test]
    async fn cancelling_a_begun_session_terminates_and_closes_it() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(server_recording_terminate(listener, None));
        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, &reaper);
        stream
            .send_audio(AudioChunk(vec![1u8; 3_200]))
            .await
            .unwrap();
        // Let the session begin and the frame go out.
        tokio::time::sleep(Duration::from_millis(300)).await;
        Box::new(stream).abort().await.unwrap();
        let seen = server.await.unwrap();
        assert_eq!(seen.texts, [ASSEMBLYAI_TERMINATE]);
        assert!(seen.closed_cleanly);
    }

    #[tokio::test]
    async fn dropping_a_begun_stream_still_terminates_it_through_the_supervisor() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(server_recording_terminate(listener, None));
        let reaper = CleanupSupervisor::new();
        let stream = test_stream(&url, &reaper);
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(stream);
        assert!(reaper.drain(Duration::from_secs(3)).await);
        let seen = server.await.unwrap();
        assert_eq!(seen.texts, [ASSEMBLYAI_TERMINATE]);
        assert!(seen.closed_cleanly);
    }

    #[tokio::test]
    async fn a_server_error_mid_recording_fails_visibly_and_still_terminates() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(server_recording_terminate(
            listener,
            Some(serde_json::json!({
                "type": "Error",
                "error_code": 3005,
                "error": "Audio transmission rate exceeded",
            })),
        ));
        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, &reaper);
        stream
            .send_audio(AudioChunk(vec![1u8; 3_200]))
            .await
            .unwrap();
        // The key is still held: let the error arrive mid-Recording. The
        // I/O task has ended by then, so only `complete()` reports it.
        tokio::time::timeout(Duration::from_secs(3), async {
            while !stream
                .io_tasks
                .front()
                .is_some_and(|task| task.is_finished())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the server error ends the session");
        let error = stream
            .complete(CapturedAudio::new(vec![1u8; 3_200]))
            .await
            .expect_err("a server error must fail the Recording");
        assert!(
            error.diagnostic().contains("3005"),
            "{}",
            error.diagnostic()
        );
        let seen = server.await.unwrap();
        // The error ended the session before the end of input: the client
        // terminated it itself, and never sent `ForceEndpoint`.
        assert_eq!(seen.texts, [ASSEMBLYAI_TERMINATE]);
        assert!(seen.closed_cleanly);
    }

    #[tokio::test]
    async fn a_begin_for_another_model_fails_and_terminates_before_any_audio() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(async move {
            let (mut socket, mut seen) = accept(&listener).await;
            send(&mut socket, begin("universal-streaming-english")).await;
            serve_until_close(&mut socket, &mut seen, |text| {
                if is_type(text, "Terminate") {
                    vec![termination()]
                } else {
                    Vec::new()
                }
            })
            .await;
            seen
        });
        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, &reaper);
        stream
            .send_audio(AudioChunk(vec![1u8; 3_200]))
            .await
            .unwrap();
        let error = stream
            .complete(CapturedAudio::new(vec![1u8; 3_200]))
            .await
            .expect_err("a model mismatch must fail");
        assert!(
            error.diagnostic().contains("universal-streaming-english"),
            "{}",
            error.diagnostic()
        );
        let seen = server.await.unwrap();
        assert!(seen.audio.is_empty(), "audio went to the wrong model");
        assert_eq!(seen.texts, [ASSEMBLYAI_TERMINATE]);
        assert!(seen.closed_cleanly);
    }

    /// Answers each connection with a 1008 concurrency close, `refusals`
    /// times, then begins normally. Returns the connection count.
    async fn concurrency_server(listener: tokio::net::TcpListener, refusals: usize) -> usize {
        let mut connections = 0;
        loop {
            let accepted =
                tokio::time::timeout(Duration::from_millis(800), accept(&listener)).await;
            let Ok((mut socket, mut seen)) = accepted else {
                return connections;
            };
            connections += 1;
            if connections <= refusals {
                let _ = socket
                    .send(Message::Close(Some(CloseFrame {
                        code: CloseCode::from(1008),
                        reason: "Unauthorized Connection: Too many concurrent sessions".into(),
                    })))
                    .await;
                while socket.next().await.is_some() {}
                continue;
            }
            send(&mut socket, begin(ASSEMBLYAI_MODEL)).await;
            serve_until_close(&mut socket, &mut seen, |text| {
                if is_type(text, "Terminate") {
                    vec![turn(0, "Made it.", true, true), termination()]
                } else {
                    Vec::new()
                }
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_concurrency_rejection_is_retried_once_then_fails_visibly() {
        // One refusal: the single short retry succeeds.
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(concurrency_server(listener, 1));
        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, &reaper);
        stream
            .send_audio(AudioChunk(vec![1u8; 3_200]))
            .await
            .unwrap();
        let transcript = stream
            .complete(CapturedAudio::new(vec![1u8; 3_200]))
            .await
            .unwrap();
        assert_eq!(transcript.text, "Made it.");
        assert_eq!(server.await.unwrap(), 2);

        // Two refusals: no third attempt, and the failure names the cap.
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(concurrency_server(listener, 2));
        let mut stream = test_stream(&url, &reaper);
        let error = stream
            .complete(CapturedAudio::new(vec![1u8; 3_200]))
            .await
            .expect_err("a second concurrency refusal must fail");
        assert_eq!(error.public_message(), ASSEMBLYAI_CONCURRENCY_MESSAGE);
        assert_eq!(server.await.unwrap(), 2);
    }

    #[tokio::test]
    async fn a_drop_after_audio_fails_without_replaying_it() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(async move {
            let (mut socket, _) = accept(&listener).await;
            send(&mut socket, begin(ASSEMBLYAI_MODEL)).await;
            while let Some(Ok(message)) = socket.next().await {
                if matches!(message, Message::Binary(_)) {
                    break;
                }
            }
            drop(socket);
            tokio::time::timeout(Duration::from_secs(1), listener.accept())
                .await
                .is_err()
        });
        let reaper = CleanupSupervisor::new();
        let mut stream = test_stream(&url, &reaper);
        stream
            .send_audio(AudioChunk(vec![1u8; 3_200]))
            .await
            .unwrap();
        let no_redial = server.await.unwrap();
        let error = stream
            .complete(CapturedAudio::new(vec![1u8; 6_400]))
            .await
            .expect_err("a drop after audio must fail visibly");
        assert!(
            error.diagnostic().starts_with("AssemblyAI"),
            "{}",
            error.diagnostic()
        );
        assert!(no_redial, "audio already delivered must never be replayed");
    }

    #[tokio::test]
    async fn key_probe_begins_terminates_and_sends_no_audio() {
        let (listener, url) = mock_listener().await;
        let server = tokio::spawn(server_recording_terminate(listener, None));
        let credential = Credential::new("probe-key".to_owned()).unwrap();
        assert_eq!(
            assemblyai_probe(&url, &credential).await,
            ProviderKeyStatus::Valid
        );
        let seen = server.await.unwrap();
        assert_eq!(seen.authorization, "probe-key");
        assert!(seen.audio.is_empty());
        assert_eq!(seen.texts, [ASSEMBLYAI_TERMINATE]);
        assert!(seen.closed_cleanly);
    }

    #[tokio::test]
    async fn key_probe_classifies_refusals() {
        let cases = [
            (
                Some((1008, "Unauthorized Connection: Invalid API key")),
                ProviderKeyStatus::InvalidKey,
            ),
            (
                Some((
                    1008,
                    "Unauthorized Connection: Too many concurrent sessions",
                )),
                ProviderKeyStatus::RateLimited,
            ),
            (
                Some((4002, "Insufficient account balance")),
                ProviderKeyStatus::QuotaExhausted,
            ),
            (None, ProviderKeyStatus::Unreachable),
        ];
        for (close, expected) in cases {
            let (listener, url) = mock_listener().await;
            let server = tokio::spawn(async move {
                let (mut socket, _) = accept(&listener).await;
                let frame = close.map(|(code, reason)| CloseFrame {
                    code: CloseCode::from(code),
                    reason: reason.into(),
                });
                let _ = socket.send(Message::Close(frame)).await;
                while socket.next().await.is_some() {}
            });
            let credential = Credential::new("probe-key".to_owned()).unwrap();
            assert_eq!(assemblyai_probe(&url, &credential).await, expected);
            server.await.unwrap();
        }
    }

    #[test]
    fn formatted_turns_win_and_partials_never_count() {
        let mut turns = AssemblyAiTurns::default();
        turns.ingest(1, "partial", false, false);
        turns.ingest(1, "two", true, false);
        turns.ingest(0, "One.", true, true);
        turns.ingest(0, "one", true, false);
        turns.ingest(1, "Two.", true, true);
        turns.ingest(2, "  ", true, true);
        assert_eq!(turns.text(), "One. Two.");
    }

    #[test]
    fn keyterms_drop_blank_and_overlong_terms_and_cap_at_one_hundred() {
        let mut terms = vec!["  ".to_owned(), "x".repeat(51), "Voisu".to_owned()];
        terms.extend((0..150).map(|index| format!("term{index}")));
        let kept = assemblyai_keyterms(&terms);
        assert_eq!(kept.len(), 100);
        assert_eq!(kept[0], "Voisu");
    }

    #[test]
    fn streaming_url_requires_wss_off_loopback_and_omits_empty_keyterms() {
        let url = assemblyai_streaming_url(ASSEMBLYAI_DEFAULT_URL, &[]).unwrap();
        assert!(url.starts_with("wss://streaming.assemblyai.com/v3/ws?"));
        assert!(!url.contains("keyterms_prompt"));
        assert!(assemblyai_streaming_url("ws://127.0.0.1:9/v3/ws", &[]).is_ok());
        assert!(assemblyai_streaming_url("ws://streaming.assemblyai.com/v3/ws", &[]).is_err());
        assert!(
            assemblyai_streaming_url("wss://user:pw@streaming.assemblyai.com/v3/ws", &[]).is_err()
        );
    }
}
