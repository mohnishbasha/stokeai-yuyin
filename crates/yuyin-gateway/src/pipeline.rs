//! Per-stream pipeline: text in, ordered PCM events out (docs/ARCHITECTURE.md section 7).
//!
//! ```text
//! push_text --normalise+segment--> pending segments --one job at a time--> WorkerPool
//!                                                                             |
//! SpeechStream::next  <------- bounded channel (Audio, SegmentDone) <---------+
//! ```
//!
//! - [`Pipeline::speak`] is the REST shape: normalise the whole text, queue its
//!   segments, close the input. [`Pipeline::open`] is the WebSocket shape: a
//!   [`StreamInput`] accepts text as it arrives and [`StreamInput::finish`] closes it.
//! - Each stream has at most one job in the pool at a time. When segment N finishes
//!   on the worker, segment N+1 is queued from the worker thread, while the async
//!   side is still encoding and writing segment N's buffered chunks. Order is
//!   therefore guaranteed and the FIFO pool queue is fair between streams.
//! - PCM flows over a bounded channel of [`PipelineConfig::audio_buffer_chunks`]
//!   events. A slow reader blocks only its own worker job (backpressure).
//! - Dropping the [`SpeechStream`] (client disconnect) cancels the stream's token:
//!   the running segment stops at the engine's next cancellation check, a queued
//!   job is skipped without calling the engine, and no further segment is queued.
//! - A panicking worker ends the stream with [`StreamError::WorkerPanicked`]; the
//!   pool replaces the worker.
//! - The pipeline yields PCM f32 at [`Pipeline::sample_rate`]. [`SpeechStream::encoded`]
//!   wraps a stream with any `yuyin-audio` [`StreamEncoder`] (PCM, WAV, Ogg Opus) and
//!   yields container bytes ready to write ([`EncodedStream`]).
//!
//! Request text is never logged. It lives only in the queued segments.

use std::collections::VecDeque;
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::mpsc;
use yuyin_audio::encoder::StreamEncoder;
use yuyin_engine::pool::{Job, JobOutcome, PoolError, PoolHandle};
use yuyin_engine::traits::{
    CancellationToken, EngineError, SegmentInput, SegmentLang, SegmentStats, SinkClosed,
    SynthOptions, VoiceId,
};
use yuyin_text::{Lang, NormaliseOptions, Segment, TextError};

/// Default bound of the per-stream event channel. Each `Audio` event is one engine
/// chunk (100 ms with `FakeEngine` defaults), so 8 keeps under a second of audio
/// buffered per stream (ARCHITECTURE section 7: "a small number of PCM chunks").
pub const DEFAULT_AUDIO_BUFFER_CHUNKS: usize = 8;

/// Pipeline settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineConfig {
    /// Capacity of each stream's event channel (at least 1).
    pub audio_buffer_chunks: usize,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            audio_buffer_chunks: DEFAULT_AUDIO_BUFFER_CHUNKS,
        }
    }
}

/// One event of a speech stream, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// PCM f32 mono at the engine sample rate, from segment `segment`.
    Audio {
        /// Segment index within the stream, from 0.
        segment: usize,
        /// The samples.
        samples: Vec<f32>,
    },
    /// Segment `segment` was fully synthesised; its audio events precede this one.
    SegmentDone {
        /// Segment index within the stream, from 0.
        segment: usize,
        /// Code point range of the segment in the text of the push that produced it.
        char_span: Range<usize>,
        /// Code points delivered by this segment (`char_span` length), for metering.
        chars: usize,
        /// What the engine produced.
        stats: SegmentStats,
    },
    /// Every segment was delivered and the input is closed. Last event.
    End,
    /// The stream failed. Audio delivered before it stays valid. Last event.
    Error(StreamError),
}

/// Why a stream ended early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamError {
    /// The engine panicked on a segment of this stream. The worker was replaced.
    WorkerPanicked,
    /// The engine returned an error.
    Engine(EngineError),
    /// The stream was cancelled.
    Cancelled,
    /// The pool queue was full when the next segment was due.
    QueueFull,
    /// The pool shut down before the stream finished.
    PoolShutdown,
    /// The audio encoder failed (the message never contains request text).
    Encoder(String),
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WorkerPanicked => f.write_str("synthesis worker failed"),
            Self::Engine(e) => e.fmt(f),
            Self::Cancelled => f.write_str("stream cancelled"),
            Self::QueueFull => f.write_str("worker pool queue is full"),
            Self::PoolShutdown => f.write_str("worker pool is shutting down"),
            Self::Encoder(message) => write!(f, "audio encoder failed: {message}"),
        }
    }
}

impl std::error::Error for StreamError {}

impl From<PoolError> for StreamError {
    fn from(e: PoolError) -> Self {
        match e {
            PoolError::QueueFull => Self::QueueFull,
            _ => Self::PoolShutdown,
        }
    }
}

/// A push or start that failed before any audio for it was produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineError {
    /// The text was rejected by the front end.
    Text(TextError),
    /// The pool queue is full (map to 503 `at_capacity`).
    QueueFull,
    /// The pool is shutting down (map to 503).
    PoolShutdown,
    /// The stream has ended or was cancelled; it takes no more text.
    StreamClosed,
}

impl fmt::Display for PipelineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(e) => e.fmt(f),
            Self::QueueFull => f.write_str("worker pool queue is full"),
            Self::PoolShutdown => f.write_str("worker pool is shutting down"),
            Self::StreamClosed => f.write_str("stream is closed"),
        }
    }
}

impl std::error::Error for PipelineError {}

impl From<TextError> for PipelineError {
    fn from(e: TextError) -> Self {
        Self::Text(e)
    }
}

impl From<PoolError> for PipelineError {
    fn from(e: PoolError) -> Self {
        match e {
            PoolError::QueueFull => Self::QueueFull,
            _ => Self::PoolShutdown,
        }
    }
}

/// Starts speech streams on a worker pool. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Pipeline {
    pool: PoolHandle,
    config: PipelineConfig,
}

impl Pipeline {
    /// A pipeline that runs synthesis on `pool`.
    #[must_use]
    pub fn new(pool: PoolHandle, config: PipelineConfig) -> Self {
        Self { pool, config }
    }

    /// Sample rate of the PCM in `Audio` events, in Hz.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.pool.sample_rate()
    }

    /// Opens a stream that takes text incrementally (WebSocket). `pace` is the
    /// request pace; each segment's `pace_hint` multiplies it.
    #[must_use]
    pub fn open(&self, voice: VoiceId, pace: f32) -> (StreamInput, SpeechStream) {
        let (tx, rx) = mpsc::channel(self.config.audio_buffer_chunks.max(1));
        let shared = Arc::new(Shared {
            pool: self.pool.clone(),
            voice,
            pace,
            cancel: CancellationToken::new(),
            state: Mutex::new(State {
                pending: VecDeque::new(),
                next_index: 0,
                in_flight: false,
                input_closed: false,
                tx: Some(tx),
                completed: false,
                failure: None,
            }),
        });
        let input = StreamInput {
            shared: Arc::clone(&shared),
        };
        let stream = SpeechStream {
            rx,
            shared,
            finished: false,
        };
        (input, stream)
    }

    /// Normalises and segments `text`, queues every segment, and closes the input
    /// (REST). Errors here happen before any audio, so the caller can still choose
    /// the HTTP status.
    ///
    /// # Errors
    ///
    /// [`PipelineError::Text`] for rejected text, [`PipelineError::QueueFull`] or
    /// [`PipelineError::PoolShutdown`] when the first segment cannot be queued.
    pub fn speak(
        &self,
        text: &str,
        opts: &NormaliseOptions<'_>,
        voice: VoiceId,
        pace: f32,
    ) -> Result<SpeechStream, PipelineError> {
        let (mut input, stream) = self.open(voice, pace);
        input.push_text(text, opts)?;
        input.finish();
        Ok(stream)
    }
}

/// A segment waiting for its turn on the pool.
struct Pending {
    index: usize,
    input: SegmentInput,
    char_span: Range<usize>,
}

struct State {
    pending: VecDeque<Pending>,
    next_index: usize,
    /// A job of this stream is queued or running in the pool.
    in_flight: bool,
    input_closed: bool,
    /// Dropped when the stream ends, which closes the channel once job sinks are gone.
    tx: Option<mpsc::Sender<StreamEvent>>,
    completed: bool,
    failure: Option<StreamError>,
}

impl State {
    fn is_open(&self) -> bool {
        self.tx.is_some()
    }

    fn fail(&mut self, error: StreamError) {
        if self.is_open() {
            self.failure = Some(error);
            self.tx = None;
            self.pending.clear();
            self.in_flight = false;
        }
    }

    fn complete(&mut self) {
        self.completed = true;
        self.tx = None;
    }
}

struct Shared {
    pool: PoolHandle,
    voice: VoiceId,
    pace: f32,
    cancel: CancellationToken,
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing panics while holding this lock (jobs run outside it).
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the next pending segment as a job, or completes or idles the stream
    /// when there is none. Called with the lock held and no job in flight. The job
    /// is submitted with [`Shared::submit`] after the lock is released, because a
    /// rejected job's [`DoneGuard`] takes the lock when it drops.
    fn next_job(self: &Arc<Self>, state: &mut State) -> Option<Job> {
        let tx = state.tx.clone()?;
        let Some(next) = state.pending.pop_front() else {
            state.in_flight = false;
            if state.input_closed {
                state.complete();
            }
            return None;
        };
        let index = next.index;
        let speed = self.pace * next.input.pace_hint;
        let guard = DoneGuard {
            shared: Some(Arc::clone(self)),
            index,
            char_span: next.char_span,
        };
        state.in_flight = true;
        Some(Job {
            segment: next.input,
            voice: self.voice.clone(),
            opts: SynthOptions { speed },
            cancel: self.cancel.clone(),
            sink: Box::new(move |pcm: &[f32]| {
                tx.blocking_send(StreamEvent::Audio {
                    segment: index,
                    samples: pcm.to_vec(),
                })
                .map_err(|_| SinkClosed)
            }),
            done: Box::new(move |outcome| guard.fire(outcome)),
        })
    }

    /// Submits a job from [`Shared::next_job`]. On rejection the stream fails with
    /// the matching error before the job is dropped. Must not hold the lock.
    fn submit(&self, job: Job) -> Result<(), PoolError> {
        self.pool.try_submit(job).map_err(|rejected| {
            self.lock().fail(rejected.error.clone().into());
            rejected.error
        })
    }

    /// Runs on the worker thread when a segment's job ends.
    fn on_done(self: &Arc<Self>, index: usize, char_span: Range<usize>, outcome: JobOutcome) {
        let produced = match outcome {
            JobOutcome::Finished(stats) => stats,
            JobOutcome::Cancelled | JobOutcome::Failed(EngineError::SinkClosed) => {
                return self.lock().fail(StreamError::Cancelled);
            }
            JobOutcome::Failed(e) => return self.lock().fail(StreamError::Engine(e)),
            JobOutcome::Panicked => return self.lock().fail(StreamError::WorkerPanicked),
        };
        // Sent outside the lock: it may block on a slow reader.
        let tx = self.lock().tx.clone();
        let delivered = tx.is_some_and(|tx| {
            tx.blocking_send(StreamEvent::SegmentDone {
                segment: index,
                chars: char_span.len(),
                char_span,
                stats: produced,
            })
            .is_ok()
        });
        let job = {
            let mut state = self.lock();
            if !delivered || self.cancel.is_cancelled() {
                state.fail(StreamError::Cancelled);
                return;
            }
            self.next_job(&mut state)
        };
        if let Some(job) = job {
            // A rejection has already failed the stream; nothing else to report here.
            let _ = self.submit(job);
        }
    }
}

/// Delivers a job's outcome to its stream, or fails the stream with
/// `PoolShutdown` if the pool drops the job without running it.
struct DoneGuard {
    shared: Option<Arc<Shared>>,
    index: usize,
    char_span: Range<usize>,
}

impl DoneGuard {
    fn fire(mut self, outcome: JobOutcome) {
        if let Some(shared) = self.shared.take() {
            shared.on_done(self.index, self.char_span.clone(), outcome);
        }
    }
}

impl Drop for DoneGuard {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.take() {
            shared.lock().fail(StreamError::PoolShutdown);
        }
    }
}

/// Feeds text into a stream. Dropping it closes the input, like [`StreamInput::finish`].
pub struct StreamInput {
    shared: Arc<Shared>,
}

impl fmt::Debug for StreamInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamInput").finish_non_exhaustive()
    }
}

impl StreamInput {
    /// Normalises and segments `text` and queues its segments after those already
    /// pushed. Returns the number of segments added.
    ///
    /// # Errors
    ///
    /// [`PipelineError::Text`] for rejected text (nothing is queued),
    /// [`PipelineError::StreamClosed`] after the stream ended or was cancelled,
    /// [`PipelineError::QueueFull`] or [`PipelineError::PoolShutdown`] when the
    /// segment cannot be queued; the stream then ends with the matching error event.
    pub fn push_text(
        &mut self,
        text: &str,
        opts: &NormaliseOptions<'_>,
    ) -> Result<usize, PipelineError> {
        let segments = yuyin_text::normalise(text, opts)?;
        self.push_segments(segments)
    }

    /// Queues already segmented text. Returns the number of segments added.
    ///
    /// # Errors
    ///
    /// As [`StreamInput::push_text`], without the text errors.
    pub fn push_segments(&mut self, segments: Vec<Segment>) -> Result<usize, PipelineError> {
        let added = segments.len();
        let mut state = self.shared.lock();
        if !state.is_open() || state.input_closed || self.shared.cancel.is_cancelled() {
            return Err(PipelineError::StreamClosed);
        }
        for segment in segments {
            let index = state.next_index;
            state.next_index += 1;
            state.pending.push_back(Pending {
                index,
                input: SegmentInput {
                    text: segment.text,
                    lang: match segment.lang {
                        Lang::Hi => SegmentLang::Hi,
                        Lang::En => SegmentLang::En,
                    },
                    pace_hint: segment.pace_hint,
                },
                char_span: segment.char_span,
            });
        }
        let job = if state.in_flight {
            None
        } else {
            self.shared.next_job(&mut state)
        };
        drop(state);
        if let Some(job) = job {
            self.shared.submit(job)?;
        }
        Ok(added)
    }

    /// Closes the input. The stream ends with `End` after the queued segments.
    pub fn finish(self) {
        drop(self);
    }
}

impl Drop for StreamInput {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.input_closed = true;
        if !state.in_flight && state.pending.is_empty() && state.is_open() {
            state.complete();
        }
    }
}

/// The receiving end of a speech stream. Dropping it cancels the stream.
pub struct SpeechStream {
    rx: mpsc::Receiver<StreamEvent>,
    shared: Arc<Shared>,
    finished: bool,
}

impl fmt::Debug for SpeechStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpeechStream")
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl SpeechStream {
    /// The next event. After `End` or `Error`, returns `None`. Cancel safe.
    pub async fn next(&mut self) -> Option<StreamEvent> {
        if self.finished {
            return None;
        }
        if let Some(event) = self.rx.recv().await {
            return Some(event);
        }
        // Every sender is gone: the stream has ended one way or the other.
        self.finished = true;
        let state = self.shared.lock();
        Some(if state.completed {
            StreamEvent::End
        } else {
            StreamEvent::Error(state.failure.clone().unwrap_or(StreamError::Cancelled))
        })
    }

    /// The stream's cancellation token, for callers that must cancel from elsewhere
    /// (for example the drain deadline). Prefer dropping the stream.
    #[must_use]
    pub fn cancellation_token(&self) -> CancellationToken {
        self.shared.cancel.clone()
    }

    /// Cancels the stream and drops it.
    pub fn cancel(self) {
        drop(self);
    }

    /// Encodes this stream's PCM with `encoder`. Dropping the result cancels synthesis.
    #[must_use]
    pub fn encoded(self, encoder: Box<dyn StreamEncoder>) -> EncodedStream {
        EncodedStream {
            stream: Some(self),
            encoder,
        }
    }
}

/// One event of an [`EncodedStream`], in order.
#[derive(Debug, Clone, PartialEq)]
pub enum EncodedEvent {
    /// Container bytes ready to write to the client (never empty).
    Bytes(Vec<u8>),
    /// Segment `segment` was fully synthesised. The encoder may still hold a partial
    /// frame of its audio; it is flushed by `End`.
    SegmentDone {
        /// Segment index within the stream, from 0.
        segment: usize,
        /// Code point range of the segment in the text of the push that produced it.
        char_span: Range<usize>,
        /// Code points delivered by this segment, for metering.
        chars: usize,
        /// What the engine produced.
        stats: SegmentStats,
    },
    /// Every segment was delivered. Carries the encoder's trailing bytes (possibly
    /// empty). Last event.
    End(Vec<u8>),
    /// The stream failed. Bytes already yielded stay valid. Last event.
    Error(StreamError),
}

/// A [`SpeechStream`] whose PCM is passed through a [`StreamEncoder`].
///
/// Encoding runs on the caller's task, one chunk at a time. An encoder failure
/// cancels synthesis and ends the stream with [`StreamError::Encoder`].
pub struct EncodedStream {
    stream: Option<SpeechStream>,
    encoder: Box<dyn StreamEncoder>,
}

impl fmt::Debug for EncodedStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncodedStream")
            .field("content_type", &self.encoder.content_type())
            .field("finished", &self.stream.is_none())
            .finish_non_exhaustive()
    }
}

impl EncodedStream {
    /// The HTTP `Content-Type` of the encoded bytes.
    #[must_use]
    pub fn content_type(&self) -> &'static str {
        self.encoder.content_type()
    }

    /// The next event. After `End` or `Error`, returns `None`. Cancel safe.
    pub async fn next(&mut self) -> Option<EncodedEvent> {
        loop {
            let event = self.stream.as_mut()?.next().await?;
            match event {
                StreamEvent::Audio { samples, .. } => match self.encoder.push_f32(&samples) {
                    Ok(bytes) if bytes.is_empty() => {}
                    Ok(bytes) => return Some(EncodedEvent::Bytes(bytes)),
                    Err(e) => return Some(self.fail(e.to_string())),
                },
                StreamEvent::SegmentDone {
                    segment,
                    char_span,
                    chars,
                    stats,
                } => {
                    return Some(EncodedEvent::SegmentDone {
                        segment,
                        char_span,
                        chars,
                        stats,
                    });
                }
                StreamEvent::End => {
                    self.stream = None;
                    return Some(match self.encoder.finish() {
                        Ok(bytes) => EncodedEvent::End(bytes),
                        Err(e) => EncodedEvent::Error(StreamError::Encoder(e.to_string())),
                    });
                }
                StreamEvent::Error(e) => {
                    self.stream = None;
                    return Some(EncodedEvent::Error(e));
                }
            }
        }
    }

    /// Ends the stream after an encoder failure: dropping the inner stream cancels
    /// synthesis.
    fn fail(&mut self, message: String) -> EncodedEvent {
        self.stream = None;
        EncodedEvent::Error(StreamError::Encoder(message))
    }

    /// The inner stream's cancellation token, or `None` once the stream has ended.
    #[must_use]
    pub fn cancellation_token(&self) -> Option<CancellationToken> {
        self.stream.as_ref().map(SpeechStream::cancellation_token)
    }
}

impl Drop for SpeechStream {
    fn drop(&mut self) {
        self.shared.cancel.cancel();
        self.shared.lock().fail(StreamError::Cancelled);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_gateway_pipeline_errors_display_and_convert() {
        assert_eq!(
            StreamError::from(PoolError::QueueFull),
            StreamError::QueueFull
        );
        assert_eq!(
            StreamError::from(PoolError::ShuttingDown),
            StreamError::PoolShutdown
        );
        assert_eq!(
            PipelineError::from(PoolError::QueueFull),
            PipelineError::QueueFull
        );
        assert_eq!(
            PipelineError::from(PoolError::ShuttingDown),
            PipelineError::PoolShutdown
        );
        assert_eq!(
            StreamError::WorkerPanicked.to_string(),
            "synthesis worker failed"
        );
        assert_eq!(
            StreamError::Engine(EngineError::Cancelled).to_string(),
            "synthesis cancelled"
        );
        assert_eq!(StreamError::Cancelled.to_string(), "stream cancelled");
        assert_eq!(
            StreamError::Encoder("x".to_owned()).to_string(),
            "audio encoder failed: x"
        );
        assert_eq!(
            StreamError::QueueFull.to_string(),
            "worker pool queue is full"
        );
        assert_eq!(
            StreamError::PoolShutdown.to_string(),
            "worker pool is shutting down"
        );
        assert_eq!(
            PipelineError::Text(TextError::Empty).to_string(),
            "text is empty after cleaning"
        );
        assert_eq!(
            PipelineError::QueueFull.to_string(),
            "worker pool queue is full"
        );
        assert_eq!(
            PipelineError::PoolShutdown.to_string(),
            "worker pool is shutting down"
        );
        assert_eq!(PipelineError::StreamClosed.to_string(), "stream is closed");
        assert_eq!(
            PipelineConfig::default().audio_buffer_chunks,
            DEFAULT_AUDIO_BUFFER_CHUNKS
        );
    }
}
