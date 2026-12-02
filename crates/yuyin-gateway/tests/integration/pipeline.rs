//! Integration tests for the per-stream pipeline (S3-T03, `docs/TEST_PLAN.md` EN-11 to EN-14,
//! EN-41, EN-46). Every test runs on `FakeEngine`, wrapped by `Probe` to observe calls.

// `assert!(a == b)` on PCM vectors: a failure must not print megabytes of samples.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::manual_assert,
    clippy::manual_assert_eq,
    clippy::assert_is_empty
)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use yuyin_audio::encoder::{EncodeError, StreamEncoder};
use yuyin_audio::pcm::{write_s16le, PcmEncoder};
use yuyin_audio::wav::WavEncoder;
use yuyin_engine::fake::{FakeConfig, FakeEngine};
use yuyin_engine::pool::{PoolConfig, WorkerPool, WORKER_THREAD_PREFIX};
use yuyin_engine::traits::{
    CancellationToken, EngineError, SegmentInput, SegmentLang, SegmentStats, SinkClosed,
    SynthOptions, SynthesisEngine, VoiceId, VoiceInfo,
};
use yuyin_gateway::pipeline::{
    EncodedEvent, Pipeline, PipelineConfig, PipelineError, SpeechStream, StreamError, StreamEvent,
};
use yuyin_text::{normalise, LanguageHint, NormaliseOptions};

const WAIT: Duration = Duration::from_secs(30);
/// Word that makes `Probe` panic. A plain lowercase word, so the normaliser keeps it.
const PANIC_WORD: &str = "kaboom";

/// `FakeEngine` plus counters, the name of every thread it ran on, and a panic trigger.
struct Probe {
    fake: FakeEngine,
    calls: AtomicUsize,
    chunks: AtomicUsize,
    threads: Mutex<HashSet<String>>,
}

impl Probe {
    fn new(config: FakeConfig) -> Arc<Self> {
        Arc::new(Self {
            fake: FakeEngine::new(config),
            calls: AtomicUsize::new(0),
            chunks: AtomicUsize::new(0),
            threads: Mutex::new(HashSet::new()),
        })
    }
}

impl SynthesisEngine for Probe {
    fn id(&self) -> &'static str {
        "probe"
    }
    fn voices(&self) -> &[VoiceInfo] {
        self.fake.voices()
    }
    fn sample_rate(&self) -> u32 {
        self.fake.sample_rate()
    }
    fn synthesise(
        &self,
        segment: &SegmentInput,
        voice: &VoiceId,
        opts: &SynthOptions,
        cancel: &CancellationToken,
        sink: &mut dyn FnMut(&[f32]) -> Result<(), SinkClosed>,
    ) -> Result<SegmentStats, EngineError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.threads
            .lock()
            .unwrap()
            .insert(std::thread::current().name().unwrap_or("").to_owned());
        if segment.text.contains(PANIC_WORD) {
            panic!("probe engine panic");
        }
        let chunks = &self.chunks;
        self.fake
            .synthesise(segment, voice, opts, cancel, &mut |pcm| {
                chunks.fetch_add(1, Ordering::SeqCst);
                sink(pcm)
            })
    }
    fn warmup(&self) -> Result<Duration, EngineError> {
        self.fake.warmup()
    }
}

fn voice() -> VoiceId {
    VoiceId::new("fake-en")
}

fn opts() -> NormaliseOptions<'static> {
    NormaliseOptions::new(LanguageHint::Auto)
}

/// Samples `FakeEngine` produces for `text` at `pace`, segment by segment, as the pipeline
/// should deliver them.
fn expected_pcm(fake: &FakeEngine, text: &str, pace: f32) -> (Vec<f32>, usize) {
    let segments = normalise(text, &opts()).unwrap();
    let mut out = Vec::new();
    for seg in &segments {
        let lang = match seg.lang {
            yuyin_text::Lang::Hi => SegmentLang::Hi,
            yuyin_text::Lang::En => SegmentLang::En,
        };
        let input = SegmentInput {
            text: seg.text.clone(),
            lang,
            pace_hint: seg.pace_hint,
        };
        fake.synthesise(
            &input,
            &voice(),
            &SynthOptions {
                speed: pace * seg.pace_hint,
            },
            &CancellationToken::new(),
            &mut |pcm| {
                out.extend_from_slice(pcm);
                Ok(())
            },
        )
        .unwrap();
    }
    (out, segments.len())
}

/// Everything a stream delivered.
#[derive(Debug, Default)]
struct Collected {
    pcm: Vec<f32>,
    audio_segments: Vec<usize>,
    done_segments: Vec<usize>,
    chars: usize,
    last: Option<StreamEvent>,
}

async fn collect(mut stream: SpeechStream) -> Collected {
    let mut out = Collected::default();
    while let Some(event) = tokio::time::timeout(WAIT, stream.next()).await.unwrap() {
        match event {
            StreamEvent::Audio { segment, samples } => {
                if out.audio_segments.last() != Some(&segment) {
                    out.audio_segments.push(segment);
                }
                out.pcm.extend_from_slice(&samples);
            }
            StreamEvent::SegmentDone { segment, chars, .. } => {
                out.done_segments.push(segment);
                out.chars += chars;
            }
            last @ (StreamEvent::End | StreamEvent::Error(_)) => out.last = Some(last),
        }
    }
    out
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Text for stream `i`: three sentences whose lengths depend on `i`, Hindi and English.
fn stream_text(i: usize) -> String {
    let filler = "ab ".repeat(i % 17);
    format!(
        "Stream {i} says hello {filler}there. नमस्ते दुनिया, आज मौसम अच्छा है {filler}। \
         The third sentence is a little longer than the others {filler}and ends here."
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn integration_gateway_pipeline_200concurrent_nocrosstalk() {
    const STREAMS: usize = 200;
    let config = FakeConfig {
        chunk_samples: 64,
        chunk_delay: Duration::ZERO,
        samples_per_char: 20,
    };
    let probe = Probe::new(config);
    let pool = WorkerPool::start(
        probe.clone(),
        PoolConfig::new(4).with_queue_capacity(STREAMS),
    )
    .unwrap();
    let pipeline = Pipeline::new(pool.handle().clone(), PipelineConfig::default());
    assert_eq!(pipeline.sample_rate(), 24_000);

    // Each stream has its own text and pace, so every expected signal is distinct and
    // any cross-talk changes at least one stream's samples.
    let reference = FakeEngine::new(config);
    let mut expected = Vec::with_capacity(STREAMS);
    let mut tasks = Vec::with_capacity(STREAMS);
    for i in 0..STREAMS {
        let text = stream_text(i);
        #[allow(clippy::cast_precision_loss)]
        let pace = 0.6 + i as f32 * 0.005;
        expected.push(expected_pcm(&reference, &text, pace));
        let stream = pipeline.speak(&text, &opts(), voice(), pace).unwrap();
        tasks.push(tokio::spawn(collect(stream)));
    }
    let distinct: HashSet<Vec<u32>> = expected
        .iter()
        .map(|(pcm, _)| pcm.iter().map(|s| s.to_bits()).collect())
        .collect();
    assert_eq!(distinct.len(), STREAMS, "expected signals must all differ");

    for (i, task) in tasks.into_iter().enumerate() {
        let got = task.await.unwrap();
        let (want, segments) = &expected[i];
        assert!(*segments >= 3, "stream {i} has {segments} segments");
        assert!(
            matches!(got.last, Some(StreamEvent::End)),
            "stream {i}: {:?}",
            got.last
        );
        let order: Vec<usize> = (0..*segments).collect();
        assert_eq!(got.audio_segments, order, "stream {i} audio order");
        assert_eq!(got.done_segments, order, "stream {i} segment order");
        assert_eq!(got.pcm.len(), want.len(), "stream {i} sample count");
        assert!(
            got.pcm == *want,
            "stream {i} audio differs from its own signal"
        );
        assert_eq!(
            got.chars,
            normalise(&stream_text(i), &opts())
                .unwrap()
                .last()
                .unwrap()
                .char_span
                .end,
            "stream {i} delivered chars"
        );
    }
    // Synthesis ran only on worker-pool threads, never on the async runtime (EN-12).
    for name in probe.threads.lock().unwrap().iter() {
        assert!(name.starts_with(WORKER_THREAD_PREFIX), "ran on {name}");
    }
    assert_eq!(pool.handle().queue_depth(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integration_gateway_pipeline_synthesis_runsonlyonworkerthreads() {
    let probe = Probe::new(FakeConfig::default());
    let pool = WorkerPool::start(probe.clone(), PoolConfig::new(2)).unwrap();
    let pipeline = Pipeline::new(pool.handle().clone(), PipelineConfig::default());
    let got = collect(
        pipeline
            .speak("Hello world. नमस्ते दुनिया।", &opts(), voice(), 1.0)
            .unwrap(),
    )
    .await;
    assert!(matches!(got.last, Some(StreamEvent::End)));
    let threads = probe.threads.lock().unwrap().clone();
    assert!(!threads.is_empty());
    for name in &threads {
        assert!(name.starts_with(WORKER_THREAD_PREFIX), "ran on {name}");
        assert!(!name.contains("tokio"), "ran on {name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integration_gateway_pipeline_clientdisconnect_cancelssynthesis() {
    // 20 ms per 120-sample chunk: one segment takes seconds, the whole text minutes.
    let probe = Probe::new(FakeConfig {
        chunk_samples: 120,
        chunk_delay: Duration::from_millis(20),
        samples_per_char: 1_200,
    });
    let pool = WorkerPool::start(probe.clone(), PoolConfig::new(2)).unwrap();
    let handle = pool.handle().clone();
    let pipeline = Pipeline::new(handle.clone(), PipelineConfig::default());
    let text = "This sentence is the first one. ".repeat(20);
    let mut stream = pipeline.speak(&text, &opts(), voice(), 1.0).unwrap();
    let first = tokio::time::timeout(WAIT, stream.next()).await.unwrap();
    assert!(matches!(first, Some(StreamEvent::Audio { segment: 0, .. })));

    // The client goes away.
    drop(stream);
    let dropped_at = Instant::now();
    tokio::task::spawn_blocking(move || {
        wait_until("worker released", || handle.busy_workers() == 0);
        assert!(
            dropped_at.elapsed() < Duration::from_millis(200),
            "running segment took {:?} to stop",
            dropped_at.elapsed()
        );
        let chunks = probe.chunks.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(150));
        // No further audio and no queued segment ever reached the engine.
        assert_eq!(probe.chunks.load(Ordering::SeqCst), chunks);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    })
    .await
    .unwrap();

    // The pool is free for the next stream.
    let next = collect(pipeline.speak("Short.", &opts(), voice(), 1.0).unwrap()).await;
    assert!(matches!(next.last, Some(StreamEvent::End)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(non_snake_case)] // the name is the scenario id fixed by the sprint plan
async fn integration_gateway_pipeline_workerpanic_errorEventAndReplacement() {
    let probe = Probe::new(FakeConfig {
        samples_per_char: 50,
        ..FakeConfig::default()
    });
    let pool = WorkerPool::start(probe.clone(), PoolConfig::new(2)).unwrap();
    let handle = pool.handle().clone();
    let pipeline = Pipeline::new(handle.clone(), PipelineConfig::default());

    let text = format!(
        "The first sentence is perfectly fine and calm. The second one says {PANIC_WORD} now."
    );
    let got = collect(pipeline.speak(&text, &opts(), voice(), 1.0).unwrap()).await;
    assert_eq!(
        got.last,
        Some(StreamEvent::Error(StreamError::WorkerPanicked))
    );
    // Audio of the segment before the panic was delivered, nothing after it.
    assert_eq!(got.done_segments, vec![0]);

    let restored = handle.clone();
    tokio::task::spawn_blocking(move || {
        wait_until("worker replaced", || {
            restored.restarts_total() == 1 && restored.live_workers() == 2
        });
    })
    .await
    .unwrap();
    assert_eq!(handle.panics_total(), 1);

    // Later streams on the same pool complete with the right audio.
    let reference = FakeEngine::new(FakeConfig {
        samples_per_char: 50,
        ..FakeConfig::default()
    });
    for _ in 0..4 {
        let text = "After the panic. नमस्ते।";
        let got = collect(pipeline.speak(text, &opts(), voice(), 1.0).unwrap()).await;
        assert!(matches!(got.last, Some(StreamEvent::End)), "{:?}", got.last);
        assert!(got.pcm == expected_pcm(&reference, text, 1.0).0);
    }
    assert_eq!(handle.live_workers(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integration_gateway_pipeline_incrementalpush_endsafterfinish() {
    let config = FakeConfig {
        samples_per_char: 30,
        ..FakeConfig::default()
    };
    let pool = WorkerPool::start(Probe::new(config), PoolConfig::new(2)).unwrap();
    let pipeline = Pipeline::new(pool.handle().clone(), PipelineConfig::default());
    let (mut input, mut stream) = pipeline.open(voice(), 1.0);

    let first = "Hello there. How are you?";
    let added = input.push_text(first, &opts()).unwrap();
    assert!(added >= 2);
    // Drain the first push. No End may arrive while input is still open.
    let mut done = 0;
    while done < added {
        match tokio::time::timeout(WAIT, stream.next()).await.unwrap() {
            Some(StreamEvent::SegmentDone { segment, .. }) => {
                assert_eq!(segment, done);
                done += 1;
            }
            Some(StreamEvent::Audio { .. }) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), stream.next())
            .await
            .is_err(),
        "stream must wait for more input"
    );

    let second = "मैं ठीक हूँ। धन्यवाद।";
    let more = input.push_text(second, &opts()).unwrap();
    input.finish();
    let rest = collect(stream).await;
    assert_eq!(rest.last, Some(StreamEvent::End));
    let order: Vec<usize> = (added..added + more).collect();
    assert_eq!(rest.done_segments, order);
    assert!(rest.pcm == expected_pcm(&FakeEngine::new(config), second, 1.0).0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integration_gateway_pipeline_errors_beforeaudio_reported() {
    let pool = WorkerPool::start(
        Arc::new(FakeEngine::default()),
        PoolConfig::new(1).with_queue_capacity(1),
    )
    .unwrap();
    let pipeline = Pipeline::new(pool.handle().clone(), PipelineConfig::default());

    // Text errors come back before any audio.
    assert!(matches!(
        pipeline.speak("   ", &opts(), voice(), 1.0),
        Err(PipelineError::Text(yuyin_text::TextError::Empty))
    ));

    // Unknown voice: the engine error ends the stream with an error event.
    let got = collect(
        pipeline
            .speak("Hello.", &opts(), VoiceId::new("nope"), 1.0)
            .unwrap(),
    )
    .await;
    assert_eq!(
        got.last,
        Some(StreamEvent::Error(StreamError::Engine(
            EngineError::UnknownVoice("nope".to_owned())
        )))
    );

    // Pushing into a stream that has already ended is refused.
    let (mut input, mut stream) = pipeline.open(VoiceId::new("nope"), 1.0);
    input.push_text("One.", &opts()).unwrap();
    loop {
        match tokio::time::timeout(WAIT, stream.next()).await.unwrap() {
            Some(StreamEvent::Error(_)) => break,
            Some(_) => {}
            None => panic!("stream ended without an error"),
        }
    }
    assert!(stream.next().await.is_none());
    assert_eq!(
        input.push_text("Two.", &opts()).unwrap_err(),
        PipelineError::StreamClosed
    );

    // A finished input with nothing pushed ends at once.
    let (input, stream) = pipeline.open(voice(), 1.0);
    drop(input);
    assert_eq!(collect(stream).await.last, Some(StreamEvent::End));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integration_gateway_pipeline_poolshutdown_streaminterrupted() {
    let pool = WorkerPool::start(
        Arc::new(FakeEngine::new(FakeConfig {
            chunk_samples: 120,
            chunk_delay: Duration::from_millis(5),
            ..FakeConfig::default()
        })),
        PoolConfig::new(1),
    )
    .unwrap();
    let handle = pool.handle().clone();
    let pipeline = Pipeline::new(handle.clone(), PipelineConfig::default());
    // Stream A occupies the only worker; stream B waits in the queue.
    let mut a = pipeline
        .speak("Long one. ".repeat(5).as_str(), &opts(), voice(), 1.0)
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(WAIT, a.next()).await.unwrap(),
        Some(StreamEvent::Audio { .. })
    ));
    let a = tokio::spawn(collect(a));
    let b = pipeline.speak("Queued.", &opts(), voice(), 1.0).unwrap();
    // Shutdown drops B unrun; A finishes its running segment and cannot queue the next.
    tokio::task::spawn_blocking(move || pool.shutdown())
        .await
        .unwrap();
    assert_eq!(
        collect(b).await.last,
        Some(StreamEvent::Error(StreamError::PoolShutdown))
    );
    assert_eq!(
        a.await.unwrap().last,
        Some(StreamEvent::Error(StreamError::PoolShutdown))
    );
    assert_eq!(
        pipeline.speak("Late.", &opts(), voice(), 1.0).unwrap_err(),
        PipelineError::PoolShutdown
    );
    assert_eq!(handle.live_workers(), 0);
}

/// Encoder that accepts `ok` pushes and then fails.
struct FailingEncoder {
    ok: usize,
}

impl StreamEncoder for FailingEncoder {
    fn content_type(&self) -> &'static str {
        "audio/x-test"
    }
    fn push_i16(&mut self, samples: &[i16]) -> Result<Vec<u8>, EncodeError> {
        if self.ok == 0 {
            return Err(EncodeError::Codec("boom".to_owned()));
        }
        self.ok -= 1;
        let mut out = Vec::new();
        write_s16le(samples, &mut out);
        Ok(out)
    }
    fn finish(&mut self) -> Result<Vec<u8>, EncodeError> {
        Ok(Vec::new())
    }
}

async fn drain_encoded(
    mut stream: yuyin_gateway::pipeline::EncodedStream,
) -> (Vec<u8>, Option<EncodedEvent>) {
    let mut bytes = Vec::new();
    let mut last = None;
    while let Some(event) = tokio::time::timeout(WAIT, stream.next()).await.unwrap() {
        match event {
            EncodedEvent::Bytes(b) => {
                assert!(!b.is_empty());
                bytes.extend_from_slice(&b);
            }
            EncodedEvent::SegmentDone { .. } => {}
            EncodedEvent::End(tail) => {
                bytes.extend_from_slice(&tail);
                last = Some(EncodedEvent::End(Vec::new()));
            }
            e @ EncodedEvent::Error(_) => last = Some(e),
        }
    }
    (bytes, last)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integration_gateway_pipeline_encoded_pcmandwav_matchexpectedbytes() {
    let config = FakeConfig {
        samples_per_char: 40,
        ..FakeConfig::default()
    };
    let pool = WorkerPool::start(Probe::new(config), PoolConfig::new(2)).unwrap();
    let pipeline = Pipeline::new(pool.handle().clone(), PipelineConfig::default());
    let text = "Hello there. नमस्ते दुनिया।";
    let (pcm, _) = expected_pcm(&FakeEngine::new(config), text, 1.0);
    let mut want = Vec::new();
    write_s16le(
        &pcm.iter()
            .copied()
            .map(yuyin_audio::pcm::f32_to_i16)
            .collect::<Vec<_>>(),
        &mut want,
    );

    let stream = pipeline.speak(text, &opts(), voice(), 1.0).unwrap();
    let encoded = stream.encoded(Box::new(PcmEncoder::new()));
    assert_eq!(encoded.content_type(), "audio/pcm;rate=24000");
    let (bytes, last) = drain_encoded(encoded).await;
    assert!(matches!(last, Some(EncodedEvent::End(_))));
    assert!(bytes == want, "PCM bytes differ from the expected signal");

    let stream = pipeline.speak(text, &opts(), voice(), 1.0).unwrap();
    let (bytes, last) = drain_encoded(stream.encoded(Box::new(WavEncoder::new()))).await;
    assert!(matches!(last, Some(EncodedEvent::End(_))));
    assert_eq!(&bytes[..4], b"RIFF");
    assert!(bytes[44..] == want[..], "WAV body differs from the PCM");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integration_gateway_pipeline_encoderfailure_cancelssynthesis() {
    let probe = Probe::new(FakeConfig {
        chunk_samples: 120,
        chunk_delay: Duration::from_millis(20),
        samples_per_char: 1_200,
    });
    let pool = WorkerPool::start(probe.clone(), PoolConfig::new(1)).unwrap();
    let handle = pool.handle().clone();
    let pipeline = Pipeline::new(handle.clone(), PipelineConfig::default());
    let text = "This sentence is the first one. ".repeat(20);
    let stream = pipeline.speak(&text, &opts(), voice(), 1.0).unwrap();
    let (bytes, last) = drain_encoded(stream.encoded(Box::new(FailingEncoder { ok: 2 }))).await;
    assert_eq!(
        bytes.len(),
        2 * 120 * 2,
        "two chunks were encoded before the failure"
    );
    assert_eq!(
        last,
        Some(EncodedEvent::Error(StreamError::Encoder(
            "encoder failure: boom".to_owned()
        )))
    );
    tokio::task::spawn_blocking(move || {
        wait_until("worker released", || handle.busy_workers() == 0);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integration_gateway_pipeline_encoded_oggopus_streamsogg() {
    let pool = WorkerPool::start(Probe::new(FakeConfig::default()), PoolConfig::new(2)).unwrap();
    let pipeline = Pipeline::new(pool.handle().clone(), PipelineConfig::default());
    let stream = pipeline
        .speak("Hello there. नमस्ते दुनिया।", &opts(), voice(), 1.0)
        .unwrap();
    let encoder = yuyin_audio::opus::OggOpusEncoder::new().unwrap();
    let (bytes, last) = drain_encoded(stream.encoded(Box::new(encoder))).await;
    assert!(matches!(last, Some(EncodedEvent::End(_))));
    assert_eq!(&bytes[..4], b"OggS");
    assert!(bytes.windows(8).any(|w| w == b"OpusHead"));
}
