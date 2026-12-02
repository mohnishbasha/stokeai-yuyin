//! `POST /v1/speech` (ARCHITECTURE sections 4.1 and 11.1).
//!
//! Everything that can fail before audio exists happens before the status line: body, JSON,
//! voice, language, pace, text, admission. The status line then waits for the first audio
//! bytes or [`FIRST_CHUNK_WAIT`], whichever comes first, so a failure in the first
//! milliseconds of synthesis is still a proper error status.
//!
//! One handler, [`speech`], is the single place later tasks wrap: admission (T09), drain
//! (T10) and metrics (T12) attach through [`SpeechPolicy::begin`] and [`StreamPermit::settle`],
//! so none of them needs to touch the streaming code.
//!
//! After the status line the body is fed by a pump task over a bounded channel. If the client
//! goes away the channel closes, the pump drops the stream, and synthesis is cancelled. A
//! synthesis failure ends the body with an I/O error so the connection is reset: a truncated
//! stream is never mistaken for a complete one. The architecture specifies no write or idle
//! timeout for REST responses, so a client that stops reading holds its worker through
//! backpressure until it disconnects.
//!
//! Request text is never logged.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    extract::rejection::BytesRejection,
    extract::State,
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Extension,
};
use http_body::Frame;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio::time::Instant;
use yuyin_audio::encoder::{EncodeError, StreamEncoder};
use yuyin_audio::opus::OggOpusEncoder;
use yuyin_audio::pcm::PcmEncoder;
use yuyin_audio::stretch::Pace;
use yuyin_audio::wav::WavEncoder;
use yuyin_engine::registry::{Voice, FAKE_VOICE_PREFIX};
use yuyin_engine::traits::VoiceId;
use yuyin_gateway::pipeline::{EncodedEvent, EncodedStream, PipelineError, StreamError};
use yuyin_text::{LanguageHint, NormaliseOptions, Segment};

use crate::admission::{RejectReason, RETRY_AFTER_MIN_SECS};
use crate::auth::Principal;
use crate::drain::Drain;
use crate::errors::{new_request_id, ApiError, ErrorCode};
use crate::rest::{body_error, text_error, AppState};

/// How long the status line waits for the first audio bytes (`SPRINT_PLAN` S3-T07: 300 ms).
pub const FIRST_CHUNK_WAIT: Duration = Duration::from_millis(300);

/// Encoded chunks buffered between the pump and the connection. Small on purpose: a slow
/// reader must slow synthesis down, not grow memory (ARCHITECTURE section 7, backpressure).
pub const BODY_BUFFER_CHUNKS: usize = 4;

/// Longest accepted caller `request_id` (ASCII letters, digits, `_`, `-`, `.`).
pub const MAX_REQUEST_ID_LEN: usize = 64;

const HEADER_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
const HEADER_VOICE: HeaderName = HeaderName::from_static("x-yuyin-voice");
const HEADER_CHARS: HeaderName = HeaderName::from_static("x-yuyin-chars");
const TRAILER_CHARS_BILLED: HeaderName = HeaderName::from_static("x-yuyin-chars-billed");
const TRAILER_TTFA_MS: HeaderName = HeaderName::from_static("x-yuyin-ttfa-ms");

/// Audio container of a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    /// Ogg Opus.
    Opus,
    /// Raw signed 16-bit little-endian PCM.
    Pcm,
    /// Streaming WAV.
    Wav,
}

impl AudioFormat {
    /// Parses the API value (`opus`, `pcm`, `wav`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "opus" => Some(Self::Opus),
            "pcm" => Some(Self::Pcm),
            "wav" => Some(Self::Wav),
            _ => None,
        }
    }

    pub(crate) fn encoder(self) -> Result<Box<dyn StreamEncoder>, EncodeError> {
        Ok(match self {
            Self::Opus => Box::new(OggOpusEncoder::new()?),
            Self::Pcm => Box::new(PcmEncoder::new()),
            Self::Wav => Box::new(WavEncoder::new()),
        })
    }
}

/// What a policy learns about a request before audio starts.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // admission reads `chars`; T12 metrics and the ledger read the rest
pub struct SpeechContext<'a> {
    /// Id of the authenticated key.
    pub key_id: &'a str,
    /// True for test-mode keys.
    pub test_mode: bool,
    /// The request id.
    pub request_id: &'a str,
    /// Catalogue id of the voice.
    pub voice: &'a str,
    /// Requested container.
    pub format: AudioFormat,
    /// Code points that would be billed if the whole text is spoken.
    pub chars: usize,
}

/// How a speech stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    /// Every segment was delivered.
    Completed,
    /// Synthesis failed after the status line was sent.
    Aborted,
    /// The client went away.
    Disconnected,
    /// The request returned an error response; no audio was sent.
    Failed,
}

/// Final accounting for a request, handed to [`StreamPermit::settle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamOutcome {
    /// How the stream ended.
    pub termination: Termination,
    /// Code points reserved.
    pub chars_reserved: usize,
    /// Code points of the segments delivered.
    pub chars_billed: usize,
    /// Time from admission to the first audio byte, if any.
    pub ttfa: Option<Duration>,
}

/// Boxed future returned by [`SpeechPolicy::begin`].
pub type PolicyFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Box<dyn StreamPermit>, ApiError>> + Send + 'a>>;

/// The one hook where reservation, admission and metrics attach to a speech request.
pub trait SpeechPolicy: Send + Sync {
    /// Decides whether the request may start.
    fn begin<'a>(&'a self, ctx: &'a SpeechContext<'a>) -> PolicyFuture<'a>;
}

/// Held for the life of a stream; settled exactly once.
pub trait StreamPermit: Send {
    /// Called once, when the stream is over.
    fn settle(self: Box<Self>, outcome: &StreamOutcome);
}

/// The policy used until the ledger and admission arrive: allows every request.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAll;

struct NoPermit;

impl StreamPermit for NoPermit {
    fn settle(self: Box<Self>, _outcome: &StreamOutcome) {}
}

impl SpeechPolicy for AllowAll {
    fn begin<'a>(&'a self, _ctx: &'a SpeechContext<'a>) -> PolicyFuture<'a> {
        Box::pin(async { Ok(Box::new(NoPermit) as Box<dyn StreamPermit>) })
    }
}

/// Body of `POST /v1/speech`. Enum-like fields stay strings so that each bad value maps to its
/// contracted error code instead of a generic parse failure.
#[derive(Debug, Deserialize)]
struct SpeechRequest {
    text: String,
    voice: String,
    language: Option<String>,
    format: Option<String>,
    pace: Option<f32>,
    normalize: Option<bool>,
    request_id: Option<String>,
}

/// Default pace (ARCHITECTURE section 11.1).
const DEFAULT_PACE: f32 = 1.0;

/// The endpoint's own failures with a fixed message (never request text).
fn invalid(message: &str) -> ApiError {
    ApiError::new(ErrorCode::InvalidRequest, message)
}

pub(crate) fn engine_unavailable() -> ApiError {
    ApiError::new(
        ErrorCode::EngineUnavailable,
        "The speech engine is unavailable.",
    )
}

/// 503 `at_capacity` with `Retry-After` of `retry_after` seconds (ARCHITECTURE section 8).
pub(crate) fn at_capacity(retry_after: u64) -> ApiError {
    ApiError::new(
        ErrorCode::AtCapacity,
        "The server is at capacity. Retry after the delay.",
    )
    .with_retry_after(retry_after)
}

/// 503 `at_capacity` for a node that is draining (ARCHITECTURE section 8: the error table lists
/// both causes under the one code). Sent before any audio.
pub(crate) fn draining(retry_after: u64) -> ApiError {
    ApiError::new(
        ErrorCode::AtCapacity,
        "The server is draining and admits no new streams. Retry after the delay.",
    )
    .with_retry_after(retry_after)
}

/// A full worker queue: counted, and answered with the admission controller's `Retry-After`
/// (the minimum when no controller is installed).
fn queue_full(state: &AppState) -> ApiError {
    state.admission.as_ref().map_or_else(
        || at_capacity(RETRY_AFTER_MIN_SECS),
        |admission| {
            admission.record_rejection(RejectReason::QueueFull);
            at_capacity(admission.retry_after_secs())
        },
    )
}

/// Maps a failure before audio to the contracted response.
pub(crate) fn pipeline_error(state: &AppState, error: &PipelineError) -> ApiError {
    match error {
        PipelineError::Text(e) => text_error(e),
        PipelineError::QueueFull => queue_full(state),
        PipelineError::PoolShutdown | PipelineError::StreamClosed => engine_unavailable(),
    }
}

/// Maps a stream failure that happened before the first byte to the contracted response.
pub(crate) fn stream_error(state: &AppState, error: &StreamError) -> ApiError {
    match error {
        StreamError::QueueFull => queue_full(state),
        _ => engine_unavailable(),
    }
}

/// A short label for logs: never the error text, which could hold engine detail.
pub(crate) fn stream_error_kind(error: &StreamError) -> &'static str {
    match error {
        StreamError::WorkerPanicked => "worker_panicked",
        StreamError::Engine(_) => "engine",
        StreamError::Cancelled => "cancelled",
        StreamError::QueueFull => "queue_full",
        StreamError::PoolShutdown => "pool_shutdown",
        StreamError::Encoder(_) => "encoder",
    }
}

fn valid_request_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_REQUEST_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Whether the caller may speak `voice`: public voices, and `fake-` dev voices only when the
/// deployment enabled them (fake engine in dev mode).
pub(crate) fn visible(state: &AppState, voice: &Voice) -> bool {
    voice.public || (state.allow_dev_voices && voice.id.starts_with(FAKE_VOICE_PREFIX))
}

/// Settles the permit exactly once, however the request ends, including the handler future
/// being dropped because the client left before the status line.
struct Settlement {
    permit: Option<Box<dyn StreamPermit>>,
    outcome: StreamOutcome,
}

impl Settlement {
    fn new(permit: Box<dyn StreamPermit>, chars_reserved: usize) -> Self {
        Self {
            permit: Some(permit),
            outcome: StreamOutcome {
                termination: Termination::Disconnected,
                chars_reserved,
                chars_billed: 0,
                ttfa: None,
            },
        }
    }

    fn end(&mut self, termination: Termination) {
        self.outcome.termination = termination;
    }
}

impl Drop for Settlement {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            permit.settle(&self.outcome);
        }
    }
}

/// One item of the response body.
enum Part {
    Data(Bytes),
    Trailers(HeaderMap),
    /// Synthesis failed after the status line: end the body with an error.
    Abort,
}

/// Response body fed by the pump: data frames, then the trailers frame.
struct SpeechBody {
    rx: mpsc::Receiver<Part>,
}

impl http_body::Body for SpeechBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(Part::Data(bytes))) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(Some(Part::Trailers(map))) => Poll::Ready(Some(Ok(Frame::trailers(map)))),
            Poll::Ready(Some(Part::Abort)) => Poll::Ready(Some(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "synthesis failed",
            )))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

fn trailers(billed: usize, ttfa: Option<Duration>) -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert(TRAILER_CHARS_BILLED, HeaderValue::from(billed));
    let ms = u64::try_from(ttfa.unwrap_or_default().as_millis()).unwrap_or(u64::MAX);
    map.insert(TRAILER_TTFA_MS, HeaderValue::from(ms));
    map
}

/// How long a cut stream waits to queue its abort marker for a client that is not reading.
const CUT_NOTICE_WAIT: Duration = Duration::from_secs(2);

/// Feeds the body until the stream ends, the client leaves, or the drain deadline cuts it.
/// `initial` holds what arrived while the status line was waiting; `ended` says the stream
/// already finished.
#[allow(clippy::too_many_arguments)] // one spawn site; a bundle struct would only rename them
async fn pump(
    stream: EncodedStream,
    tx: mpsc::Sender<Part>,
    mut settlement: Settlement,
    initial: Vec<Bytes>,
    ended: bool,
    request_id: String,
    started: Instant,
    drain: Drain,
) {
    tokio::select! {
        () = pump_stream(stream, &tx, &mut settlement, initial, ended, &request_id, started) => {}
        // Selected against the whole pump, so a client that stopped reading cannot hide the
        // cut. The pump is dropped first, which drops the stream and cancels synthesis; the
        // permit settles for the segments delivered so far (`Aborted` bills only those).
        () = drain.cut_requested() => {
            tracing::warn!(request_id, "speech stream cut at the drain deadline");
            settlement.end(Termination::Aborted);
            let _ = tokio::time::timeout(CUT_NOTICE_WAIT, tx.send(Part::Abort)).await;
        }
    }
}

async fn pump_stream(
    mut stream: EncodedStream,
    tx: &mpsc::Sender<Part>,
    settlement: &mut Settlement,
    initial: Vec<Bytes>,
    ended: bool,
    request_id: &str,
    started: Instant,
) {
    for bytes in initial {
        if tx.send(Part::Data(bytes)).await.is_err() {
            return;
        }
    }
    if ended {
        settlement.end(Termination::Completed);
        let map = trailers(settlement.outcome.chars_billed, settlement.outcome.ttfa);
        let _ = tx.send(Part::Trailers(map)).await;
        return;
    }
    loop {
        // A closed channel means the client is gone: return, which drops the stream and so
        // cancels synthesis, even while the engine is silent.
        let event = tokio::select! {
            () = tx.closed() => return,
            event = stream.next() => event,
        };
        match event {
            Some(EncodedEvent::Bytes(bytes)) => {
                settlement
                    .outcome
                    .ttfa
                    .get_or_insert_with(|| started.elapsed());
                if tx.send(Part::Data(Bytes::from(bytes))).await.is_err() {
                    return;
                }
            }
            Some(EncodedEvent::SegmentDone { chars, .. }) => {
                settlement.outcome.chars_billed += chars;
            }
            Some(EncodedEvent::End(rest)) => {
                if !rest.is_empty() && tx.send(Part::Data(Bytes::from(rest))).await.is_err() {
                    return;
                }
                settlement.end(Termination::Completed);
                let map = trailers(settlement.outcome.chars_billed, settlement.outcome.ttfa);
                let _ = tx.send(Part::Trailers(map)).await;
                return;
            }
            Some(EncodedEvent::Error(error)) => {
                tracing::warn!(
                    request_id,
                    kind = stream_error_kind(&error),
                    "speech stream aborted"
                );
                settlement.end(Termination::Aborted);
                let _ = tx.send(Part::Abort).await;
                return;
            }
            None => {
                settlement.end(Termination::Aborted);
                let _ = tx.send(Part::Abort).await;
                return;
            }
        }
    }
}

/// Serves `POST /v1/speech` (PRD FR-001). Admission, drain and metrics wrap this function or
/// plug in through [`SpeechPolicy`]; they do not belong inside it.
pub async fn speech(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    match handle(&state, &principal, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn handle(
    state: &AppState,
    principal: &Principal,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    let bytes = body.map_err(|rejection| body_error(&rejection))?;
    let request: SpeechRequest = serde_json::from_slice(&bytes)
        .map_err(|_| invalid("The body must be JSON with string fields `text` and `voice`."))?;
    let request_id = match request.request_id.as_deref() {
        None => new_request_id(),
        Some(id) if valid_request_id(id) => id.to_owned(),
        Some(_) => {
            return Err(invalid(
                "`request_id` must be 1 to 64 letters, digits, `_`, `-` or `.`.",
            ));
        }
    };
    serve(state, principal, request, &request_id)
        .await
        .map_err(|error| error.with_request_id(request_id))
}

/// Validated, normalised request.
struct Prepared {
    voice: Voice,
    format: AudioFormat,
    pace: f32,
    segments: Vec<Segment>,
    chars: usize,
}

async fn prepare(state: &AppState, request: SpeechRequest) -> Result<Prepared, ApiError> {
    let format = match request.format.as_deref() {
        None => AudioFormat::Opus,
        Some(value) => AudioFormat::parse(value)
            .ok_or_else(|| invalid("`format` must be one of opus, pcm, wav."))?,
    };
    let pace = request.pace.unwrap_or(DEFAULT_PACE);
    Pace::new(pace).map_err(|_| invalid("`pace` must be between 0.5 and 2.0."))?;
    let language = request.language.as_deref().unwrap_or("auto");
    let hint = LanguageHint::parse(language).map_err(|e| text_error(&e))?;
    let voice = state
        .voices
        .get(&request.voice)
        .filter(|voice| visible(state, voice))
        .ok_or_else(|| ApiError::new(ErrorCode::UnknownVoice, "Unknown voice."))?
        .clone();
    if language != "auto" && !voice.supports(language) {
        return Err(ApiError::new(
            ErrorCode::UnsupportedLanguage,
            "The voice does not support the requested language.",
        ));
    }
    let max_chars = state.max_text_chars;
    let normalize = request.normalize.unwrap_or(true);
    let text = request.text;
    // CPU work stays off the async runtime (AGENTS.md).
    let segments = tokio::task::spawn_blocking(move || {
        let options = NormaliseOptions {
            max_chars,
            normalize,
            ..NormaliseOptions::new(hint)
        };
        yuyin_text::normalise(&text, &options)
    })
    .await
    .map_err(|_| engine_unavailable())?
    .map_err(|e| text_error(&e))?;
    // Segment spans tile the cleaned text, so the last end is the billable code point count.
    let chars = segments.last().map_or(0, |s| s.char_span.end);
    Ok(Prepared {
        voice,
        format,
        pace,
        segments,
        chars,
    })
}

async fn serve(
    state: &AppState,
    principal: &Principal,
    request: SpeechRequest,
    request_id: &str,
) -> Result<Response, ApiError> {
    let prepared = prepare(state, request).await?;
    let pipeline = state.pipeline.as_ref().ok_or_else(engine_unavailable)?;
    let encoder = prepared
        .format
        .encoder()
        .map_err(|_| engine_unavailable())?;
    // Ids are validated ASCII slugs, so these cannot fail; the error path is for safety only.
    let voice_header =
        HeaderValue::from_str(&prepared.voice.id).map_err(|_| engine_unavailable())?;
    let request_id_header = HeaderValue::from_str(request_id).map_err(|_| engine_unavailable())?;
    let context = SpeechContext {
        key_id: &principal.key_id,
        test_mode: principal.test_mode,
        request_id,
        voice: &prepared.voice.id,
        format: prepared.format,
        chars: prepared.chars,
    };
    let permit = state.policy.begin(&context).await?;
    // Dropped before the status line (the client left): settles as `Disconnected`. The error
    // paths below mark it `Failed`: an error response was sent and no audio.
    let mut settlement = Settlement::new(permit, prepared.chars);

    let (mut input, stream) = pipeline.open(
        VoiceId::new(prepared.voice.engine_voice.clone()),
        prepared.pace,
    );
    if let Err(error) = input.push_segments(prepared.segments) {
        settlement.end(Termination::Failed);
        return Err(pipeline_error(state, &error));
    }
    input.finish();
    let mut stream = stream.encoded(encoder);
    let content_type = stream.content_type();

    // Wait for the first audio bytes, but not longer than FIRST_CHUNK_WAIT, so a failure before
    // audio is still an error status and a slow engine does not hold the status line back.
    let admitted = Instant::now();
    let deadline = admitted + FIRST_CHUNK_WAIT;
    let mut initial = Vec::new();
    let mut ended = false;
    loop {
        let Ok(event) = tokio::time::timeout_at(deadline, stream.next()).await else {
            break;
        };
        match event {
            Some(EncodedEvent::Bytes(bytes)) => {
                settlement.outcome.ttfa = Some(admitted.elapsed());
                initial.push(Bytes::from(bytes));
                break;
            }
            Some(EncodedEvent::SegmentDone { chars, .. }) => {
                settlement.outcome.chars_billed += chars;
            }
            Some(EncodedEvent::End(rest)) => {
                if !rest.is_empty() {
                    initial.push(Bytes::from(rest));
                }
                ended = true;
                break;
            }
            Some(EncodedEvent::Error(error)) => {
                tracing::warn!(
                    request_id,
                    kind = stream_error_kind(&error),
                    "speech failed before audio"
                );
                settlement.end(Termination::Failed);
                return Err(stream_error(state, &error));
            }
            None => {
                settlement.end(Termination::Failed);
                return Err(engine_unavailable());
            }
        }
    }

    let mut response = Response::new(Body::empty());
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(HEADER_REQUEST_ID, request_id_header);
    headers.insert(HEADER_VOICE, voice_header);
    headers.insert(HEADER_CHARS, HeaderValue::from(prepared.chars));
    headers.insert(
        header::TRAILER,
        HeaderValue::from_static("x-yuyin-chars-billed, x-yuyin-ttfa-ms"),
    );
    *response.status_mut() = StatusCode::OK;

    let (tx, rx) = mpsc::channel(BODY_BUFFER_CHUNKS);
    tokio::spawn(pump(
        stream,
        tx,
        settlement,
        initial,
        ended,
        request_id.to_owned(),
        admitted,
        state.drain.clone(),
    ));
    *response.body_mut() = Body::new(SpeechBody { rx });
    Ok(response)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, PoisonError};

    use axum::{
        body::Body,
        http::{header, Request},
        Router,
    };
    use tower::ServiceExt;
    use yuyin_engine::fake::{FakeConfig, FakeEngine};
    use yuyin_engine::pool::{PoolConfig, WorkerPool};
    use yuyin_engine::registry::VoiceRegistry;
    use yuyin_engine::traits::{
        CancellationToken, EngineError, SegmentInput, SegmentStats, SinkClosed, SynthOptions,
        SynthesisEngine, VoiceId, VoiceInfo,
    };

    use super::*;
    use crate::rest::{
        router,
        test_support::{token, TableVerifier},
        AppState,
    };
    use yuyin_gateway::pipeline::{Pipeline, PipelineConfig};

    /// Word that makes [`Flaky`] fail the segment that holds it.
    pub const FAIL_WORD: &str = "kaboom";

    /// Public voices backed by the fake engine, one backed by a voice the engine lacks, a dev
    /// voice, and a non-public voice that is not a dev voice.
    pub const CATALOGUE: &str = r#"
schema_version = 1

[[voice]]
id = "hi-f-one"
display_name = "One"
name_status = "approved"
public = true
engine_voice = "fake-hi"
languages = ["hi", "hinglish"]
gender = "female"
style = "neutral"
licence_ref = "x.md"
sample_text = "namaste"

[[voice]]
id = "en-m-two"
display_name = "Two"
name_status = "approved"
public = true
engine_voice = "fake-en"
languages = ["en-IN", "en-US"]
gender = "male"
style = "conversational"
licence_ref = "x.md"
sample_text = "hello"

[[voice]]
id = "hi-f-broken"
display_name = "Broken"
name_status = "approved"
public = true
engine_voice = "no-such-engine-voice"
languages = ["hi"]
gender = "female"
style = "neutral"
licence_ref = "x.md"
sample_text = "namaste"

[[voice]]
id = "fake-hi"
display_name = "Fake Hindi"
name_status = "not-applicable"
public = false
engine_voice = "fake-hi"
languages = ["hi"]
gender = "neutral"
style = "neutral"
licence_ref = "fake-engine.md"
sample_text = "test"

[[voice]]
id = "hi-f-hidden"
display_name = "Hidden"
name_status = "approved"
public = false
engine_voice = "fake-hi"
languages = ["hi"]
gender = "female"
style = "neutral"
licence_ref = "x.md"
sample_text = "namaste"
"#;

    /// `FakeEngine` that fails any segment containing [`FAIL_WORD`].
    pub struct Flaky(pub FakeEngine);

    impl SynthesisEngine for Flaky {
        fn id(&self) -> &'static str {
            "flaky"
        }
        fn voices(&self) -> &[VoiceInfo] {
            self.0.voices()
        }
        fn sample_rate(&self) -> u32 {
            self.0.sample_rate()
        }
        fn synthesise(
            &self,
            segment: &SegmentInput,
            voice: &VoiceId,
            opts: &SynthOptions,
            cancel: &CancellationToken,
            sink: &mut dyn FnMut(&[f32]) -> Result<(), SinkClosed>,
        ) -> Result<SegmentStats, EngineError> {
            if segment.text.contains(FAIL_WORD) {
                return Err(EngineError::Internal("injected".to_owned()));
            }
            self.0.synthesise(segment, voice, opts, cancel, sink)
        }
        fn warmup(&self) -> Result<Duration, EngineError> {
            self.0.warmup()
        }
    }

    /// Records every settled outcome and can refuse requests.
    #[derive(Default)]
    pub struct Recorder {
        /// Outcomes in settlement order.
        pub outcomes: Mutex<Vec<StreamOutcome>>,
        /// Requests seen by `begin`, as `(voice, chars)`.
        pub begun: Mutex<Vec<(String, usize)>>,
        /// When set, `begin` fails with this error.
        pub deny: Mutex<Option<ApiError>>,
    }

    struct Permit(Arc<Recorder>);

    impl StreamPermit for Permit {
        fn settle(self: Box<Self>, outcome: &StreamOutcome) {
            self.0
                .outcomes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(outcome.clone());
        }
    }

    impl SpeechPolicy for Arc<Recorder> {
        fn begin<'a>(&'a self, ctx: &'a SpeechContext<'a>) -> PolicyFuture<'a> {
            let denied = self
                .deny
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            self.begun
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((ctx.voice.to_owned(), ctx.chars));
            let recorder = Arc::clone(self);
            Box::pin(async move {
                match denied {
                    Some(error) => Err(error),
                    None => Ok(Box::new(Permit(recorder)) as Box<dyn StreamPermit>),
                }
            })
        }
    }

    impl Recorder {
        /// Waits until `n` outcomes were settled and returns them.
        pub async fn settled(&self, n: usize) -> Vec<StreamOutcome> {
            for _ in 0..500 {
                {
                    let all = self.outcomes.lock().unwrap_or_else(PoisonError::into_inner);
                    if all.len() >= n {
                        return all.clone();
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("no {n} settled outcomes within 5 s");
        }
    }

    /// A router wired to a fake-engine pool.
    pub struct Rig {
        /// The router under test.
        pub app: Router,
        /// The pool, kept alive for the test.
        pub pool: WorkerPool,
        /// The policy seen by the router.
        pub recorder: Arc<Recorder>,
    }

    impl Rig {
        /// `workers` threads, `queue` jobs, an engine built by `engine`.
        pub fn new(
            workers: usize,
            queue: usize,
            engine: Arc<dyn SynthesisEngine>,
            dev_voices: bool,
        ) -> Self {
            let mut config = PoolConfig::new(workers).with_queue_capacity(queue);
            config.pin_cores = false;
            let pool = WorkerPool::start(engine, config).unwrap();
            let recorder = Arc::new(Recorder::default());
            let verifier = TableVerifier(HashMap::from([
                (token("a"), "key-a".to_owned()),
                (token("b"), "key-b".to_owned()),
            ]));
            let state = AppState::new(
                VoiceRegistry::parse(CATALOGUE).unwrap(),
                "https://api.example.test/",
                Arc::new(verifier),
            )
            .with_pipeline(Pipeline::new(
                pool.handle().clone(),
                PipelineConfig::default(),
            ))
            .with_policy(Arc::new(Arc::clone(&recorder)))
            .with_dev_voices(dev_voices);
            Self {
                app: router(state),
                pool,
                recorder,
            }
        }

        /// A rig on `FakeEngine` with `config`, one worker.
        pub fn fake(config: FakeConfig) -> Self {
            Self::new(1, 16, Arc::new(FakeEngine::new(config)), false)
        }

        /// Posts `body` as key `a`, asking for trailers when `trailers` is set.
        pub async fn post(&self, body: &str, trailers: bool) -> axum::response::Response {
            self.post_as(Some(&token("a")), body, trailers).await
        }

        /// Posts `body` with `auth` as the bearer token.
        pub async fn post_as(
            &self,
            auth: Option<&str>,
            body: &str,
            trailers: bool,
        ) -> axum::response::Response {
            let mut req = Request::builder()
                .method("POST")
                .uri("/v1/speech")
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(t) = auth {
                req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
            }
            if trailers {
                req = req.header(header::TE, "trailers");
            }
            let req = req.body(Body::from(body.to_owned())).unwrap();
            self.app.clone().oneshot(req).await.unwrap()
        }
    }
}

#[cfg(test)]
#[allow(
    non_snake_case,
    reason = "test names follow docs/SPRINT_PLAN.md S3-T07 exactly"
)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use axum::http::StatusCode;
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use yuyin_engine::fake::{FakeConfig, FakeEngine};

    use super::test_support::*;
    use super::*;
    use crate::rest::test_support::token;

    /// 13 code points: "नमस्ते दुनिया" is 6 + 1 + 6.
    const HINDI: &str = "नमस्ते दुनिया";

    fn slow(delay_ms: u64) -> FakeConfig {
        FakeConfig {
            chunk_delay: Duration::from_millis(delay_ms),
            ..FakeConfig::default()
        }
    }

    fn request(text: &str, extra: &Value) -> String {
        let mut body = json!({ "text": text, "voice": "hi-f-one" });
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        body.to_string()
    }

    async fn json_of(res: axum::response::Response) -> (StatusCode, axum::http::HeaderMap, Value) {
        let (parts, body) = res.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        (
            parts.status,
            parts.headers,
            serde_json::from_slice(&bytes).unwrap_or_default(),
        )
    }

    /// About 1,000 code points of Hindi and English sentences.
    fn long_text() -> String {
        let sentence = "नमस्ते दुनिया, यह एक लंबा वाक्य है। Hello world, this is a sentence. ";
        let mut text = String::new();
        while text.chars().count() < 1000 {
            text.push_str(sentence);
        }
        text.chars().take(1000).collect()
    }

    #[tokio::test]
    async fn integration_gateway_speech_longinput_bytesarriveBeforeCompletion() {
        // 1,000 characters at 50 ms of audio each is 50 s of audio: 500 chunks of 100 ms.
        // At 20 ms per chunk the whole stream needs about 10 s.
        let rig = Rig::fake(slow(20));
        let started = Instant::now();
        let res = rig.post(&request(&long_text(), &json!({})), false).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["content-type"], "audio/ogg; codecs=opus");
        let mut body = res.into_body();
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert!(!first.is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "first bytes took {:?}",
            started.elapsed()
        );
        // The engine is still busy: bytes arrived before synthesis completed.
        assert_eq!(rig.pool.handle().busy_workers(), 1);
        drop(body);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one table of every contracted error code
    async fn integration_gateway_speech_eachErrorCode_returnsContractedResponse() {
        use crate::errors::ErrorCode as E;
        let secret = "SECRETWORDXYZ";
        let rig = Rig::fake(FakeConfig::default());
        let too_long = request(&"a".repeat(5001), &json!({}));
        let oversized = request(&"a".repeat(70_000), &json!({}));
        let cases: Vec<(&str, String, StatusCode, &str)> = vec![
            (
                "malformed json",
                "{".into(),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "missing text",
                r#"{"voice":"hi-f-one"}"#.into(),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "empty text",
                request("", &json!({})),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "bad format",
                request(secret, &json!({"format":"mp3"})),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "pace low",
                request(secret, &json!({"pace":0.4})),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "pace high",
                request(secret, &json!({"pace":2.1})),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "too long",
                too_long,
                StatusCode::PAYLOAD_TOO_LARGE,
                "text_too_long",
            ),
            (
                "body too large",
                oversized,
                StatusCode::PAYLOAD_TOO_LARGE,
                "text_too_long",
            ),
            (
                "unknown voice",
                json!({"text": secret, "voice": "nope"}).to_string(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown_voice",
            ),
            (
                "hidden voice",
                json!({"text": secret, "voice": "hi-f-hidden"}).to_string(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown_voice",
            ),
            (
                "dev voice off",
                json!({"text": secret, "voice": "fake-hi"}).to_string(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown_voice",
            ),
            (
                "bad language",
                request(secret, &json!({"language":"fr"})),
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported_language",
            ),
            (
                "voice lacks language",
                request(secret, &json!({"language":"en-US"})),
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported_language",
            ),
            (
                "engine voice missing",
                json!({"text": secret, "voice": "hi-f-broken"}).to_string(),
                StatusCode::SERVICE_UNAVAILABLE,
                "engine_unavailable",
            ),
        ];
        for (name, body, status, code) in cases {
            let (got, _, v) = json_of(rig.post(&body, false).await).await;
            assert_eq!(got, status, "{name}");
            assert_eq!(v["error"]["code"], code, "{name}");
            assert!(
                v["error"]["request_id"]
                    .as_str()
                    .unwrap()
                    .starts_with("req_"),
                "{name}"
            );
            assert!(!v.to_string().contains(secret), "{name} echoed the text");
        }
        // 401 without or with a wrong key.
        let (status, _, v) =
            json_of(rig.post_as(None, &request(HINDI, &json!({})), false).await).await;
        assert_eq!(
            (status, &v["error"]["code"]),
            (StatusCode::UNAUTHORIZED, &json!("invalid_api_key"))
        );
        // Errors from the policy: 402, 403 (two codes), 503 at_capacity with Retry-After.
        let injected = [
            (
                E::InsufficientCredits,
                StatusCode::PAYMENT_REQUIRED,
                "insufficient_credits",
                None,
            ),
            (
                E::KeyRestricted,
                StatusCode::FORBIDDEN,
                "key_restricted",
                None,
            ),
            (
                E::OrgSuspended,
                StatusCode::FORBIDDEN,
                "org_suspended",
                None,
            ),
            (
                E::AtCapacity,
                StatusCode::SERVICE_UNAVAILABLE,
                "at_capacity",
                Some(3_u64),
            ),
        ];
        for (code, status, wire, retry) in injected {
            let mut error = ApiError::new(code, "Refused.");
            if let Some(s) = retry {
                error = error.with_retry_after(s);
            }
            *rig.recorder.deny.lock().unwrap() = Some(error);
            let (got, headers, v) =
                json_of(rig.post(&request(secret, &json!({})), false).await).await;
            assert_eq!(got, status, "{wire}");
            assert_eq!(v["error"]["code"], wire);
            assert_eq!(
                headers.get("retry-after").is_some(),
                retry.is_some(),
                "{wire}"
            );
            assert!(!v.to_string().contains(secret));
        }
        *rig.recorder.deny.lock().unwrap() = None;
        // 429: the 21st call within a second (PRD FR-019: 20 per second per key).
        let rig = Rig::fake(FakeConfig::default());
        let b = token("b");
        let mut last = StatusCode::OK;
        let mut retry_after = None;
        for _ in 0..21 {
            let res = rig
                .post_as(Some(&b), &request("hi", &json!({})), false)
                .await;
            last = res.status();
            retry_after = res.headers().get("retry-after").cloned();
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
        assert!(retry_after.is_some());
        // 503 engine_unavailable when no engine is configured.
        let mut state = crate::rest::test_support::state();
        state.pipeline = None;
        let app = crate::rest::router(state);
        let (status, _, v) = crate::rest::test_support::post_json(
            &app,
            "/v1/speech",
            Some(&token("a")),
            &request(HINDI, &json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v["error"]["code"], "engine_unavailable");
    }

    #[tokio::test]
    async fn integration_gateway_speech_trailers_billedcharsandttfapresent() {
        let rig = Rig::fake(FakeConfig::default());
        let res = rig
            .post(&request(HINDI, &json!({"request_id": "my-req-1"})), true)
            .await;
        assert_eq!(res.status(), StatusCode::OK);
        let h = res.headers().clone();
        assert_eq!(h["x-request-id"], "my-req-1");
        assert_eq!(h["x-yuyin-voice"], "hi-f-one");
        assert_eq!(h["x-yuyin-chars"], "13");
        assert_eq!(h["trailer"], "x-yuyin-chars-billed, x-yuyin-ttfa-ms");
        let collected = res.into_body().collect().await.unwrap();
        let trailers = collected.trailers().cloned().unwrap();
        assert_eq!(trailers["x-yuyin-chars-billed"], "13");
        let ttfa: u64 = trailers["x-yuyin-ttfa-ms"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(ttfa < 5_000, "{ttfa}");
        assert!(!collected.to_bytes().is_empty());
        let outcomes = rig.recorder.settled(1).await;
        assert_eq!(outcomes[0].termination, Termination::Completed);
        assert_eq!(
            (outcomes[0].chars_reserved, outcomes[0].chars_billed),
            (13, 13)
        );
        // A generated request id is used when the caller sends none.
        let res = rig.post(&request(HINDI, &json!({})), false).await;
        assert!(res.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .starts_with("req_"));
    }

    #[tokio::test]
    async fn integration_gateway_speech_formats_pcmandwav_contenttypeandsize() {
        let rig = Rig::fake(FakeConfig::default());
        // 13 code points at 50 ms is 0.65 s: 15,600 samples, 31,200 bytes of s16le.
        let res = rig
            .post(&request(HINDI, &json!({"format":"pcm"})), false)
            .await;
        assert_eq!(res.headers()["content-type"], "audio/pcm;rate=24000");
        assert_eq!(
            res.into_body().collect().await.unwrap().to_bytes().len(),
            31_200
        );
        let res = rig
            .post(&request(HINDI, &json!({"format":"wav"})), false)
            .await;
        assert_eq!(res.headers()["content-type"], "audio/wav");
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(bytes.len(), 44 + 31_200);
    }

    #[tokio::test]
    async fn integration_gateway_speech_headers_sentafterfirstchunkor300ms() {
        // Slow engine: the first chunk takes 700 ms, so the status line waits for the 300 ms cap.
        let rig = Rig::fake(slow(700));
        let started = Instant::now();
        let res = rig
            .post(&request(HINDI, &json!({"format":"pcm"})), false)
            .await;
        let waited = started.elapsed();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(waited >= Duration::from_millis(290), "{waited:?}");
        assert!(waited < Duration::from_millis(650), "{waited:?}");
        drop(res);
        // Fast engine: the status line goes out with the first chunk, long before 300 ms.
        let rig = Rig::fake(FakeConfig::default());
        let started = Instant::now();
        let res = rig
            .post(&request(HINDI, &json!({"format":"pcm"})), false)
            .await;
        assert!(
            started.elapsed() < Duration::from_millis(290),
            "{:?}",
            started.elapsed()
        );
        drop(res);
        // A failure before the first chunk is still a proper error status.
        let rig = Rig::fake(FakeConfig::default());
        let body = json!({"text": HINDI, "voice": "hi-f-broken"}).to_string();
        let (status, _, v) = json_of(rig.post(&body, false).await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v["error"]["code"], "engine_unavailable");
        let outcomes = rig.recorder.settled(1).await;
        assert_eq!(outcomes[0].termination, Termination::Failed);
        assert_eq!(outcomes[0].chars_billed, 0);
    }

    #[tokio::test]
    async fn integration_gateway_speech_clientdisconnect_cancelssynthesis() {
        let rig = Rig::fake(slow(20));
        let res = rig.post(&request(&long_text(), &json!({})), false).await;
        let mut body = res.into_body();
        body.frame().await.unwrap().unwrap();
        assert_eq!(rig.pool.handle().busy_workers(), 1);
        drop(body);
        for _ in 0..200 {
            if rig.pool.handle().busy_workers() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(rig.pool.handle().busy_workers(), 0, "worker still held");
        let outcomes = rig.recorder.settled(1).await;
        assert_eq!(outcomes.len(), 1, "settled exactly once");
        assert_eq!(outcomes[0].termination, Termination::Disconnected);
        assert!(outcomes[0].chars_billed < outcomes[0].chars_reserved);
    }

    #[tokio::test]
    async fn integration_gateway_speech_midstreamfailure_abortsandbillsdelivered() {
        let engine = Arc::new(Flaky(FakeEngine::default()));
        let rig = Rig::new(1, 16, engine, false);
        let text = format!("{HINDI}। Second {FAIL_WORD} sentence.");
        let res = rig
            .post(&request(&text, &json!({"format":"pcm"})), true)
            .await;
        assert_eq!(res.status(), StatusCode::OK);
        let reserved: usize = res.headers()["x-yuyin-chars"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        // The body ends in an error, never in a clean end, and carries no trailers.
        assert!(res.into_body().collect().await.is_err());
        let outcomes = rig.recorder.settled(1).await;
        assert_eq!(outcomes[0].termination, Termination::Aborted);
        assert_eq!(outcomes[0].chars_reserved, reserved);
        assert!(
            outcomes[0].chars_billed > 0 && outcomes[0].chars_billed < reserved,
            "{outcomes:?}"
        );
    }

    #[tokio::test]
    async fn integration_gateway_speech_queuefull_503atcapacitywithretryafter() {
        let rig = Rig::new(1, 1, Arc::new(FakeEngine::new(slow(50))), false);
        // The first stream occupies the only worker.
        let first = rig.post(&request(&long_text(), &json!({})), false).await;
        assert_eq!(first.status(), StatusCode::OK);
        let mut first = first.into_body();
        first.frame().await.unwrap().unwrap();
        // The second queues behind it (its headers wait for the 300 ms cap).
        let app = rig.app.clone();
        let queued_body = request(&long_text(), &json!({}));
        let queued = tokio::spawn(async move {
            let req = axum::http::Request::builder()
                .method("POST")
                .uri("/v1/speech")
                .header("authorization", format!("Bearer {}", token("b")))
                .body(axum::body::Body::from(queued_body))
                .unwrap();
            tower::ServiceExt::oneshot(app, req).await.unwrap()
        });
        for _ in 0..200 {
            if rig.pool.handle().queue_depth() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(rig.pool.handle().queue_depth(), 1);
        // The third finds the queue full.
        let (status, headers, v) =
            json_of(rig.post(&request(HINDI, &json!({})), false).await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v["error"]["code"], "at_capacity");
        assert!(headers.contains_key("retry-after"));
        assert!(v["error"]["retry_after"].is_u64());
        drop(first);
        drop(queued.await.unwrap());
    }

    #[tokio::test]
    async fn integration_gateway_speech_devvoice_onlywhenallowed() {
        let body = json!({"text": HINDI, "voice": "fake-hi"}).to_string();
        let off = Rig::new(1, 16, Arc::new(FakeEngine::default()), false);
        let (status, _, v) = json_of(off.post(&body, false).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(v["error"]["code"], "unknown_voice");
        let on = Rig::new(1, 16, Arc::new(FakeEngine::default()), true);
        let res = on.post(&body, false).await;
        assert_eq!(res.status(), StatusCode::OK);
        drop(res);
        // A non-public voice without the `fake-` prefix stays hidden even with dev voices on.
        let hidden = json!({"text": HINDI, "voice": "hi-f-hidden"}).to_string();
        let (status, _, v) = json_of(on.post(&hidden, false).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(v["error"]["code"], "unknown_voice");
    }
}
