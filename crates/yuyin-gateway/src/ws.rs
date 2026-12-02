//! `GET /v1/speech/stream` (ARCHITECTURE sections 4.2 and 11.8, PRD FR-002).
//!
//! One connection is one task. After the upgrade it goes through three phases: authenticate
//! (only when the upgrade carried no `Authorization` header), `start`, then the stream loop.
//! The loop waits on the socket, the synthesis stream, a ping timer and the idle and duration
//! deadlines at once, so none of them can starve another.
//!
//! * Text is held in a [`TextBuffer`] until a clause boundary, `flush` or `end`. A partial word
//!   is never released: an LLM token stream is cut at word boundaries only.
//! * Backpressure: audio is written with one `send` at a time and the synthesis stream is not
//!   polled while a write is pending, so its bounded channel fills and the worker blocks on
//!   this stream only. A write that makes no progress for `stall_timeout` (30 s) drops the
//!   connection and the stream is settled for the segments already delivered.
//! * Admission, reservation and metrics attach through [`SpeechPolicy`] exactly as for REST.
//!   The policy is asked once, at `start`, with `chars: 0`: the incremental per-message
//!   reservation of section 4.2 needs a policy method that does not exist yet (ledger task).
//!
//! Request text is never logged and never echoed in an error frame.

use std::time::Duration;

use axum::{
    body::Bytes,
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::{interval_at, sleep_until, timeout, Instant, MissedTickBehavior};
use yuyin_audio::stretch::Pace;
use yuyin_engine::registry::Voice;
use yuyin_engine::traits::VoiceId;
use yuyin_gateway::pipeline::{EncodedEvent, EncodedStream, StreamInput};
use yuyin_text::segment::LATER_SEGMENT_MAX_CP;
use yuyin_text::{LanguageHint, NormaliseOptions, Segment, TextError};

use crate::auth::{self, KeyVerifier, Principal};
use crate::errors::{new_request_id, ApiError, ErrorCode};
use crate::metrics::Metrics;
use crate::rest::{text_error, AppState};
use crate::speech::{
    engine_unavailable, pipeline_error, stream_error, stream_error_kind, visible, AudioFormat,
    SpeechContext, StreamOutcome, StreamPermit, Termination,
};

/// Route path of the endpoint.
pub const PATH: &str = "/v1/speech/stream";

/// Code points per connection (PRD FR-002, ARCHITECTURE 11.9).
pub const MAX_CHARS: usize = 20_000;
/// Longest connection (PRD FR-002: 10 minutes).
pub const MAX_DURATION: Duration = Duration::from_secs(600);
/// No client frame for this long closes the connection (PRD FR-002: 30 s).
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Server ping interval (PRD FR-002: 20 s).
pub const PING_INTERVAL: Duration = Duration::from_secs(20);
/// A write that makes no progress for this long closes the stream (S3-T08: 30 s).
pub const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Sample rate announced in `started` (ARCHITECTURE 11.8: fixed by the contract).
const SAMPLE_RATE: u32 = 24_000;
/// Largest accepted client message. 20,000 code points of JSON-escaped text fit with room.
const MAX_MESSAGE_BYTES: usize = 256 * 1024;
/// How long to wait for the peer's close frame after sending ours.
const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// Default pace (ARCHITECTURE 11.1).
const DEFAULT_PACE: f32 = 1.0;

const CLOSE_NORMAL: u16 = 1000;
const CLOSE_PROTOCOL: u16 = 1002;
const CLOSE_POLICY: u16 = 1008;
const CLOSE_INTERNAL: u16 = 1011;

const BINARY_MESSAGE: &str = "Messages must be JSON text frames.";

/// Limits and timeouts of one connection. Tests scale them down.
#[derive(Debug, Clone, Copy)]
pub struct WsLimits {
    /// Code points per connection.
    pub max_chars: usize,
    /// Longest connection.
    pub max_duration: Duration,
    /// No client frames for this long closes the connection.
    pub idle_timeout: Duration,
    /// Server ping interval.
    pub ping_interval: Duration,
    /// A write stalled this long closes the connection.
    pub stall_timeout: Duration,
}

impl Default for WsLimits {
    fn default() -> Self {
        Self {
            max_chars: MAX_CHARS,
            max_duration: MAX_DURATION,
            idle_timeout: IDLE_TIMEOUT,
            ping_interval: PING_INTERVAL,
            stall_timeout: STALL_TIMEOUT,
        }
    }
}

/// Holds incoming text until it can be spoken.
///
/// A clause ends at `\n`, `;` or the Hindi danda `।`, or at `.`, `,`, `:`, `!`, `?` followed by
/// whitespace. The soft marks wait for the next character so that `3.14`, `1,000` and `10:30`
/// are not cut. Text after the last boundary stays held. A clause that grows past
/// [`LATER_SEGMENT_MAX_CP`] without a boundary is released up to its last whole word.
#[derive(Debug, Default)]
pub struct TextBuffer {
    buf: String,
}

impl TextBuffer {
    /// Appends text.
    pub fn push(&mut self, text: &str) {
        self.buf.push_str(text);
    }

    /// Code points held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.chars().count()
    }

    /// The text up to the last clause boundary, or up to the last whole word when the held
    /// text is longer than one segment. Call until it returns `None`.
    pub fn take_ready(&mut self) -> Option<String> {
        let end = self.last_boundary().or_else(|| {
            if self.len() <= LATER_SEGMENT_MAX_CP {
                return None;
            }
            // Cut at the last whitespace: the word after it may still be growing.
            self.buf
                .char_indices()
                .filter(|(_, c)| c.is_whitespace())
                .map(|(i, _)| i)
                .next_back()
                .filter(|&i| i > 0)
        })?;
        Some(self.split_off_front(end))
    }

    /// Everything held, partial word included (`flush` and `end`).
    pub fn take_all(&mut self) -> Option<String> {
        let all = std::mem::take(&mut self.buf);
        let all = all.trim();
        (!all.is_empty()).then(|| all.to_owned())
    }

    /// Byte index just after the last boundary.
    fn last_boundary(&self) -> Option<usize> {
        let mut last = None;
        let mut chars = self.buf.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            let end = i + c.len_utf8();
            let hard = matches!(c, '\n' | ';' | '।');
            let soft = matches!(c, '.' | ',' | ':' | '!' | '?')
                && chars.peek().is_some_and(|&(_, n)| n.is_whitespace());
            if hard || soft {
                last = Some(end);
            }
        }
        last
    }

    fn split_off_front(&mut self, end: usize) -> String {
        let rest = self.buf.split_off(end);
        let front = std::mem::replace(&mut self.buf, rest.trim_start().to_owned());
        front.trim().to_owned()
    }
}

/// Messages from the client. Not `Debug`: `Text` carries request text.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ClientMessage {
    Auth {
        api_key: String,
    },
    Start {
        voice: String,
        language: Option<String>,
        format: Option<String>,
        pace: Option<f32>,
    },
    Text {
        text: String,
    },
    Flush,
    End,
}

fn parse(text: &str) -> Result<ClientMessage, ApiError> {
    serde_json::from_str(text).map_err(|_| {
        invalid("Messages are JSON objects with a `type` of auth, start, text, flush or end.")
    })
}

fn invalid(message: &str) -> ApiError {
    ApiError::new(ErrorCode::InvalidRequest, message)
}

/// `GET /v1/speech/stream`. A valid `Authorization` header is checked before the upgrade, so
/// a bad key is a plain 401. Without one the connection upgrades and expects
/// `{"type":"auth","api_key":...}` first (browsers cannot set headers).
pub async fn upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    socket: WebSocketUpgrade,
) -> Response {
    let span = tracing::Span::current();
    let principal = if headers.contains_key(header::AUTHORIZATION) {
        match auth::authenticate(&headers, state.verifier.as_ref()) {
            Ok(principal) => Some(principal),
            Err(error) => return error.into_response(),
        }
    } else {
        None
    };
    socket
        .max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| {
            let session = async move {
                let mut conn = Conn {
                    deadline: Instant::now() + state.ws.max_duration,
                    limits: state.ws,
                    metrics: state.metrics.clone(),
                    socket,
                };
                // Every path ends the connection; the result only says which.
                let _ = conn.session(&state, principal).await;
            };
            // The upgrade runs on its own task: keep the request span (id, key, trace).
            tracing::Instrument::instrument(session, span)
        })
}

/// The connection is over and has been closed or abandoned.
struct Over;

struct Conn {
    socket: WebSocket,
    limits: WsLimits,
    metrics: Metrics,
    /// When the connection reaches its maximum duration.
    deadline: Instant,
}

/// What the socket gave us.
enum Incoming {
    Text(String),
    Ignore,
    Binary,
    Gone,
}

fn classify(message: Option<Result<Message, axum::Error>>) -> Incoming {
    match message {
        None | Some(Err(_) | Ok(Message::Close(_))) => Incoming::Gone,
        Some(Ok(Message::Text(text))) => Incoming::Text(text.as_str().to_owned()),
        Some(Ok(Message::Binary(_))) => Incoming::Binary,
        Some(Ok(Message::Ping(_) | Message::Pong(_))) => Incoming::Ignore,
    }
}

fn error_frame(error: &ApiError) -> Value {
    let mut frame = json!({
        "type": "error",
        "code": error.code().as_str(),
        "message": error.message(),
    });
    if let (Some(seconds), Some(map)) = (error.retry_after(), frame.as_object_mut()) {
        map.insert("retry_after".to_owned(), json!(seconds));
    }
    frame
}

impl Conn {
    /// Counts an error frame in `yuyin_requests_total`. The 101 upgrade was counted by the
    /// request middleware, so a connection that fails is counted twice: once as 101 and once
    /// with its error status and code.
    fn count_error(&self, error: &ApiError) {
        self.metrics.record_request(
            "speech_stream",
            error.code().status().as_u16(),
            error.code().as_str(),
        );
    }

    /// Sends one message. A write that makes no progress for the stall timeout, or fails,
    /// ends the connection: the client is not reading or is gone.
    async fn send(&mut self, message: Message) -> Result<(), Over> {
        match timeout(self.limits.stall_timeout, self.socket.send(message)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(Over),
            Err(_) => {
                tracing::warn!("websocket write stalled; closing the stream");
                Err(Over)
            }
        }
    }

    async fn send_json(&mut self, value: Value) -> Result<(), Over> {
        self.send(Message::text(value.to_string())).await
    }

    /// Sends the close frame and waits briefly for the peer's.
    async fn close(&mut self, code: u16, reason: &'static str) {
        let frame = CloseFrame {
            code,
            reason: reason.into(),
        };
        if self.send(Message::Close(Some(frame))).await.is_err() {
            return;
        }
        let socket = &mut self.socket;
        let _ = timeout(CLOSE_WAIT, async {
            while let Some(Ok(message)) = socket.recv().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;
    }

    /// An error frame, then the close.
    async fn fail(&mut self, error: &ApiError, code: u16) -> Over {
        self.count_error(error);
        if self.send_json(error_frame(error)).await.is_ok() {
            self.close(code, "error").await;
        }
        Over
    }

    /// Waits for the next client text frame before the idle or duration deadline.
    async fn recv_text(&mut self) -> Result<String, Over> {
        let idle = Instant::now() + self.limits.idle_timeout;
        loop {
            let message = tokio::select! {
                () = sleep_until(self.deadline) => {
                    self.close(CLOSE_NORMAL, "max_duration").await;
                    return Err(Over);
                }
                () = sleep_until(idle) => {
                    self.close(CLOSE_NORMAL, "idle_timeout").await;
                    return Err(Over);
                }
                message = self.socket.recv() => message,
            };
            match classify(message) {
                Incoming::Text(text) => return Ok(text),
                Incoming::Ignore => {}
                Incoming::Binary => {
                    return Err(self.fail(&invalid(BINARY_MESSAGE), CLOSE_PROTOCOL).await);
                }
                Incoming::Gone => return Err(Over),
            }
        }
    }

    async fn session(
        &mut self,
        state: &AppState,
        principal: Option<Principal>,
    ) -> Result<(), Over> {
        let principal = match principal {
            Some(principal) => principal,
            None => self.first_message_auth(state.verifier.as_ref()).await?,
        };
        tracing::Span::current().record("key_id", principal.key_id.as_str());
        let text = self.recv_text().await?;
        let start = match parse(&text) {
            Ok(ClientMessage::Start {
                voice,
                language,
                format,
                pace,
            }) => Start {
                voice,
                language,
                format,
                pace,
            },
            Ok(_) => {
                return Err(self
                    .fail(
                        &invalid("The first message must be `start`."),
                        CLOSE_PROTOCOL,
                    )
                    .await);
            }
            Err(error) => return Err(self.fail(&error, CLOSE_PROTOCOL).await),
        };
        let mut live = match Self::open(state, &principal, start).await {
            Ok(live) => live,
            Err(error) => return Err(self.fail(&error, CLOSE_POLICY).await),
        };
        let started = json!({
            "type": "started",
            "request_id": live.request_id,
            "sample_rate": SAMPLE_RATE,
        });
        self.send_json(started).await?;
        self.stream_loop(&mut live).await
    }

    async fn first_message_auth(&mut self, verifier: &dyn KeyVerifier) -> Result<Principal, Over> {
        let text = self.recv_text().await?;
        let denied = || ApiError::new(ErrorCode::InvalidApiKey, "Missing or invalid API key.");
        match parse(&text) {
            Ok(ClientMessage::Auth { api_key }) => match verifier.verify(&api_key) {
                Ok(principal) => Ok(principal),
                Err(_) => Err(self.fail(&denied(), CLOSE_POLICY).await),
            },
            _ => Err(self.fail(&denied(), CLOSE_POLICY).await),
        }
    }

    /// Validates `start`, applies the rate limit, asks the policy, and opens the stream.
    async fn open(state: &AppState, principal: &Principal, start: Start) -> Result<Live, ApiError> {
        let prepared = prepare(state, &start)?;
        let pipeline = state.pipeline.as_ref().ok_or_else(engine_unavailable)?;
        let encoder = prepared
            .format
            .encoder()
            .map_err(|_| engine_unavailable())?;
        if let Err(wait) = state.speech_limiter.check(&principal.key_id) {
            let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
            return Err(ApiError::new(
                ErrorCode::RateLimited,
                "Rate limit exceeded. Retry after the delay.",
            )
            .with_retry_after(seconds.max(1)));
        }
        let request_id = new_request_id();
        tracing::Span::current().record("request_id", request_id.as_str());
        let context = SpeechContext {
            key_id: &principal.key_id,
            test_mode: principal.test_mode,
            request_id: &request_id,
            voice: &prepared.voice.id,
            format: prepared.format,
            chars: 0,
        };
        let permit = state
            .begin(&context)
            .await
            .map_err(|e| e.with_request_id(request_id.clone()))?;
        let (input, stream) = pipeline.open(
            VoiceId::new(prepared.voice.engine_voice.clone()),
            prepared.pace,
        );
        Ok(Live {
            guard: Guard::new(permit),
            state: state.clone(),
            request_id,
            input: Some(input),
            stream: stream.encoded(encoder),
            buffer: TextBuffer::default(),
            hint: prepared.hint,
            pending_error: None,
            ended: false,
            accepted: 0,
            pushed: 0,
            delivered: 0,
            segment_clock: None,
            segment_first_bytes: None,
            admitted: Instant::now(),
        })
    }

    async fn stream_loop(&mut self, live: &mut Live) -> Result<(), Over> {
        let mut ping = interval_at(
            Instant::now() + self.limits.ping_interval,
            self.limits.ping_interval,
        );
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut idle = Instant::now() + self.limits.idle_timeout;
        loop {
            // The handlers below run after these futures are dropped, so they may use the
            // socket. While a handler awaits a write, nothing is read from the synthesis
            // stream: that is the backpressure.
            tokio::select! {
                () = sleep_until(self.deadline) => {
                    live.guard.end(Termination::Aborted);
                    self.close(CLOSE_NORMAL, "max_duration").await;
                    return Err(Over);
                }
                () = sleep_until(idle), if !live.ended => {
                    live.guard.end(Termination::Disconnected);
                    self.close(CLOSE_NORMAL, "idle_timeout").await;
                    return Err(Over);
                }
                _ = ping.tick() => {
                    self.send(Message::Ping(Bytes::new())).await?;
                }
                event = live.stream.next() => {
                    if self.on_event(live, event).await? {
                        return Ok(());
                    }
                }
                message = self.socket.recv() => {
                    match classify(message) {
                        Incoming::Gone => return Err(Over),
                        Incoming::Ignore => {}
                        Incoming::Binary => {
                            live.guard.end(Termination::Aborted);
                            return Err(self.fail(&invalid(BINARY_MESSAGE), CLOSE_PROTOCOL).await);
                        }
                        Incoming::Text(text) => {
                            idle = Instant::now() + self.limits.idle_timeout;
                            self.on_text(live, &text).await?;
                        }
                    }
                }
            }
        }
    }

    /// Handles one client message. An error means the connection was closed.
    async fn on_text(&mut self, live: &mut Live, text: &str) -> Result<(), Over> {
        let message = match parse(text) {
            Ok(message) => message,
            Err(error) => return Err(self.violation(live, &error).await),
        };
        // After `end`, or after the code point limit, the input is closed. The limit case
        // ignores what still arrives; after `end` only a repeated `end` is harmless.
        if live.ended {
            return match message {
                ClientMessage::End => Ok(()),
                _ if live.pending_error.is_some() => Ok(()),
                _ => Err(self
                    .violation(live, &invalid("The stream already ended."))
                    .await),
            };
        }
        match message {
            ClientMessage::Text { text } => {
                let count = text.chars().count();
                if live.accepted + count > self.limits.max_chars {
                    live.pending_error = Some(ApiError::new(
                        ErrorCode::TextTooLong,
                        "The connection reached its text limit.",
                    ));
                    self.release(live, true).await?;
                    live.finish_input();
                } else {
                    live.accepted += count;
                    live.guard.outcome.chars_reserved = live.accepted;
                    live.buffer.push(&text);
                    self.release(live, false).await?;
                }
            }
            ClientMessage::Flush => self.release(live, true).await?,
            ClientMessage::End => {
                self.release(live, true).await?;
                live.finish_input();
            }
            ClientMessage::Auth { .. } | ClientMessage::Start { .. } => {
                return Err(self
                    .violation(
                        live,
                        &invalid("`auth` and `start` are only valid once, first."),
                    )
                    .await);
            }
        }
        Ok(())
    }

    async fn violation(&mut self, live: &mut Live, error: &ApiError) -> Over {
        live.guard.end(Termination::Aborted);
        self.fail(error, CLOSE_PROTOCOL).await
    }

    /// Pushes ready text (or everything, for `flush` and `end`) to the pipeline.
    async fn release(&mut self, live: &mut Live, all: bool) -> Result<(), Over> {
        loop {
            let chunk = if all {
                live.buffer.take_all()
            } else {
                live.buffer.take_ready()
            };
            let Some(chunk) = chunk else {
                return Ok(());
            };
            if let Err(error) = live.push(chunk, self.limits.max_chars).await {
                live.guard.end(Termination::Aborted);
                return Err(self.fail(&error, CLOSE_INTERNAL).await);
            }
            if all {
                return Ok(());
            }
        }
    }

    /// Handles one stream event. `Ok(true)` means the stream completed and was closed.
    async fn on_event(
        &mut self,
        live: &mut Live,
        event: Option<EncodedEvent>,
    ) -> Result<bool, Over> {
        match event {
            Some(EncodedEvent::Bytes(bytes)) => {
                live.note_bytes();
                self.send(Message::Binary(Bytes::from(bytes))).await?;
            }
            Some(EncodedEvent::SegmentDone { chars, .. }) => {
                live.guard.outcome.chars_billed += chars;
                let ttfa = live.segment_done();
                let frame = json!({
                    "type": "segment",
                    "chars": chars,
                    "ttfa_ms": u64::try_from(ttfa.as_millis()).unwrap_or(u64::MAX),
                });
                self.send_json(frame).await?;
            }
            Some(EncodedEvent::End(rest)) => {
                if !rest.is_empty() {
                    self.send(Message::Binary(Bytes::from(rest))).await?;
                }
                live.guard.end(Termination::Completed);
                if let Some(error) = live.pending_error.take() {
                    self.count_error(&error);
                    self.send_json(error_frame(&error)).await?;
                    self.close(CLOSE_POLICY, "text_too_long").await;
                } else {
                    let done = json!({
                        "type": "done",
                        "chars_billed": live.guard.outcome.chars_billed,
                    });
                    self.send_json(done).await?;
                    self.close(CLOSE_NORMAL, "done").await;
                }
                return Ok(true);
            }
            Some(EncodedEvent::Error(error)) => {
                tracing::warn!(
                    request_id = live.request_id,
                    kind = stream_error_kind(&error),
                    "websocket stream aborted"
                );
                live.guard.end(Termination::Aborted);
                let error = stream_error(&live.state, &error);
                return Err(self.fail(&error, CLOSE_INTERNAL).await);
            }
            None => {
                live.guard.end(Termination::Aborted);
                return Err(self.fail(&engine_unavailable(), CLOSE_INTERNAL).await);
            }
        }
        Ok(false)
    }
}

/// The fields of `start`.
struct Start {
    voice: String,
    language: Option<String>,
    format: Option<String>,
    pace: Option<f32>,
}

/// A validated `start`.
struct Prepared {
    voice: Voice,
    format: AudioFormat,
    pace: f32,
    hint: LanguageHint,
}

/// The same checks as `POST /v1/speech`, with the same codes, minus the text.
fn prepare(state: &AppState, start: &Start) -> Result<Prepared, ApiError> {
    let format = match start.format.as_deref() {
        None => AudioFormat::Opus,
        Some(value) => AudioFormat::parse(value)
            .ok_or_else(|| invalid("`format` must be one of opus, pcm, wav."))?,
    };
    let pace = start.pace.unwrap_or(DEFAULT_PACE);
    Pace::new(pace).map_err(|_| invalid("`pace` must be between 0.5 and 2.0."))?;
    let language = start.language.as_deref().unwrap_or("auto");
    let hint = LanguageHint::parse(language).map_err(|e| text_error(&e))?;
    let voice = state
        .voices
        .get(&start.voice)
        .filter(|voice| visible(state, voice))
        .ok_or_else(|| ApiError::new(ErrorCode::UnknownVoice, "Unknown voice."))?
        .clone();
    if language != "auto" && !voice.supports(language) {
        return Err(ApiError::new(
            ErrorCode::UnsupportedLanguage,
            "The voice does not support the requested language.",
        ));
    }
    Ok(Prepared {
        voice,
        format,
        pace,
        hint,
    })
}

/// Settles the permit exactly once, however the connection ends.
struct Guard {
    permit: Option<Box<dyn StreamPermit>>,
    outcome: StreamOutcome,
}

impl Guard {
    fn new(permit: Box<dyn StreamPermit>) -> Self {
        Self {
            permit: Some(permit),
            outcome: StreamOutcome {
                termination: Termination::Disconnected,
                chars_reserved: 0,
                chars_billed: 0,
                ttfa: None,
            },
        }
    }

    fn end(&mut self, termination: Termination) {
        self.outcome.termination = termination;
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            permit.settle(&self.outcome);
        }
    }
}

/// State of an admitted stream.
struct Live {
    guard: Guard,
    /// Maps a full worker queue to the admission controller's `Retry-After`.
    state: AppState,
    request_id: String,
    /// `None` once the client sent `end` or crossed the limit.
    input: Option<StreamInput>,
    stream: EncodedStream,
    buffer: TextBuffer,
    hint: LanguageHint,
    /// Sent instead of `done` when the stream ends: the code point limit was crossed.
    pending_error: Option<ApiError>,
    ended: bool,
    /// Code points accepted so far, against the connection limit.
    accepted: usize,
    /// Segments queued, and segments fully delivered.
    pushed: usize,
    delivered: usize,
    /// When the segment now being synthesised was queued, or the previous one finished.
    segment_clock: Option<Instant>,
    /// When its first audio bytes were written.
    segment_first_bytes: Option<Instant>,
    admitted: Instant,
}

impl Live {
    fn finish_input(&mut self) {
        self.ended = true;
        if let Some(input) = self.input.take() {
            input.finish();
        }
    }

    /// Normalises `chunk` off the async runtime and queues its segments.
    async fn push(&mut self, chunk: String, max_chars: usize) -> Result<(), ApiError> {
        let hint = self.hint;
        let span = tracing::info_span!("normalise");
        if self.state.debug_log_text {
            // Opt-in (`YUYIN_DEBUG_LOG_TEXT`, refused in prod). The only place text is logged.
            tracing::debug!(text = %chunk, "request text");
        }
        let segments = tokio::task::spawn_blocking(move || -> Result<Vec<Segment>, TextError> {
            span.in_scope(|| {
                let options = NormaliseOptions {
                    max_chars,
                    ..NormaliseOptions::new(hint)
                };
                yuyin_text::normalise(&chunk, &options)
            })
        })
        .await
        .map_err(|_| engine_unavailable())?;
        let segments = match segments {
            Ok(segments) => segments,
            // Whitespace or control characters only: nothing to say.
            Err(TextError::Empty) => return Ok(()),
            Err(error) => return Err(text_error(&error)),
        };
        let input = self.input.as_mut().ok_or_else(engine_unavailable)?;
        let added = input
            .push_segments(segments)
            .map_err(|e| pipeline_error(&self.state, &e))?;
        self.pushed += added;
        if added > 0 {
            self.segment_clock.get_or_insert_with(Instant::now);
        }
        Ok(())
    }

    /// Records the first audio bytes of the stream and of the current segment.
    fn note_bytes(&mut self) {
        let now = Instant::now();
        self.guard
            .outcome
            .ttfa
            .get_or_insert_with(|| now.duration_since(self.admitted));
        self.segment_first_bytes.get_or_insert(now);
    }

    /// Closes the current segment and returns its time to first audio.
    fn segment_done(&mut self) -> Duration {
        self.delivered += 1;
        let ttfa = match (self.segment_clock, self.segment_first_bytes.take()) {
            (Some(from), Some(first)) => first.duration_since(from),
            _ => Duration::ZERO,
        };
        self.segment_clock = (self.delivered < self.pushed).then(Instant::now);
        ttfa
    }
}

#[cfg(test)]
mod tests;
