//! Scenarios for `GET /v1/speech/stream` (`docs/TEST_PLAN.md` section 6.8, S3-T08).
//!
//! Each test starts the real router on a loopback port and talks to it with a WebSocket client.
//! Durations that the contract fixes at 10 minutes or 30 s are scaled down through
//! [`WsLimits`]; one `#[ignore]`d test runs the 30 s stall on the real clock.
#![allow(clippy::assert_is_empty, clippy::cast_precision_loss)]
#![allow(
    non_snake_case,
    reason = "test names follow docs/SPRINT_PLAN.md S3-T08 exactly"
)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, protocol::frame::coding::CloseCode, Message,
};
use tokio_tungstenite::WebSocketStream;
use yuyin_engine::fake::{FakeConfig, FakeEngine};
use yuyin_engine::pool::{PoolConfig, WorkerPool};
use yuyin_engine::registry::VoiceRegistry;
use yuyin_gateway::pipeline::{Pipeline, PipelineConfig};

use super::*;
use crate::errors::{ApiError, ErrorCode};
use crate::rest::{
    router,
    test_support::{token, TableVerifier},
    AppState,
};
use crate::speech::test_support::{Recorder, CATALOGUE};
use crate::speech::{StreamOutcome, Termination};

/// Samples per second of the fake engine, and bytes per PCM sample.
const RATE: f64 = 24_000.0;
const PCM_BYTES_PER_SAMPLE: usize = 2;

struct Server {
    addr: SocketAddr,
    recorder: Arc<Recorder>,
    _pool: WorkerPool,
}

async fn server_with(engine: FakeConfig, limits: WsLimits) -> Server {
    let mut config = PoolConfig::new(2).with_queue_capacity(16);
    config.pin_cores = false;
    let pool = WorkerPool::start(Arc::new(FakeEngine::new(engine)), config).unwrap();
    let recorder = Arc::new(Recorder::default());
    let verifier = TableVerifier(HashMap::from([(token("a"), "key-a".to_owned())]));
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
    .with_ws_limits(limits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server {
        addr,
        recorder,
        _pool: pool,
    }
}

async fn server() -> Server {
    server_with(FakeConfig::default(), WsLimits::default()).await
}

/// What a client sees, with the time it arrived.
#[derive(Debug)]
enum Seen {
    Json(Value),
    Binary(Vec<u8>),
    Ping,
    Close(Option<CloseCode>),
    Gone,
}

#[derive(Debug)]
struct Client {
    ws: WebSocketStream<TcpStream>,
}

impl Client {
    async fn connect(addr: SocketAddr, auth: Option<&str>) -> Result<Self, String> {
        let mut request = format!("ws://{addr}{PATH}").into_client_request().unwrap();
        if let Some(key) = auth {
            request
                .headers_mut()
                .insert("authorization", format!("Bearer {key}").parse().unwrap());
        }
        let stream = TcpStream::connect(addr).await.unwrap();
        match tokio_tungstenite::client_async(request, stream).await {
            Ok((ws, _)) => Ok(Self { ws }),
            Err(e) => Err(e.to_string()),
        }
    }

    async fn authed(addr: SocketAddr) -> Self {
        Self::connect(addr, Some(&token("a"))).await.unwrap()
    }

    async fn send(&mut self, value: Value) {
        self.ws
            .send(Message::text(value.to_string()))
            .await
            .unwrap();
    }

    async fn start(&mut self, extra: Value) {
        let mut start = json!({ "type": "start", "voice": "hi-f-one", "format": "pcm" });
        if let (Some(s), Some(e)) = (start.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                s.insert(k.clone(), v.clone());
            }
        }
        self.send(start).await;
    }

    async fn text(&mut self, text: &str) {
        self.send(json!({ "type": "text", "text": text })).await;
    }

    /// The next frame, or `Gone` after `wait`.
    async fn next(&mut self, wait: Duration) -> Seen {
        match tokio::time::timeout(wait, self.ws.next()).await {
            Err(_) => Seen::Gone,
            Ok(None | Some(Err(_))) => Seen::Close(None),
            Ok(Some(Ok(Message::Text(t)))) => Seen::Json(serde_json::from_str(t.as_str()).unwrap()),
            Ok(Some(Ok(Message::Binary(b)))) => Seen::Binary(b.to_vec()),
            Ok(Some(Ok(Message::Ping(_)))) => Seen::Ping,
            Ok(Some(Ok(Message::Close(f)))) => Seen::Close(f.map(|f| f.code)),
            Ok(Some(Ok(_))) => Box::pin(self.next(wait)).await,
        }
    }

    /// Reads the JSON frame `type`, skipping audio, or panics.
    async fn expect_json(&mut self, kind: &str) -> Value {
        loop {
            match self.next(Duration::from_secs(5)).await {
                Seen::Json(v) if v["type"] == kind => return v,
                Seen::Json(v) => panic!("wanted {kind}, got {v}"),
                Seen::Binary(_) | Seen::Ping => {}
                other => panic!("wanted {kind}, got {other:?}"),
            }
        }
    }

    /// Reads to the end. Returns every JSON frame, the audio bytes and the close code.
    async fn drain(&mut self) -> Transcript {
        let mut t = Transcript::default();
        loop {
            match self.next(Duration::from_secs(10)).await {
                Seen::Json(v) => t.json.push(v),
                Seen::Binary(b) => t.audio.extend(b),
                Seen::Ping => {}
                Seen::Close(code) => {
                    t.close = code;
                    return t;
                }
                Seen::Gone => panic!("no close within 10 s: {t:?}"),
            }
        }
    }
}

#[derive(Debug, Default)]
struct Transcript {
    json: Vec<Value>,
    audio: Vec<u8>,
    close: Option<CloseCode>,
}

impl Transcript {
    fn of(&self, kind: &str) -> Vec<&Value> {
        self.json.iter().filter(|v| v["type"] == kind).collect()
    }
}

/// Reads until `kind` or the socket closes; returns the frame if it came.
async fn error_of(client: &mut Client) -> Value {
    client.expect_json("error").await
}

fn scaled(f: impl FnOnce(&mut WsLimits)) -> WsLimits {
    let mut limits = WsLimits::default();
    f(&mut limits);
    limits
}

// ---- protocol ----

#[tokio::test]
async fn integration_gateway_ws_startTextEnd_yieldsStartedAudioSegmentDone() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    let started = c.expect_json("started").await;
    assert_eq!(started["sample_rate"], 24_000);
    assert!(started["request_id"]
        .as_str()
        .is_some_and(|r| !r.is_empty()));
    c.text("Hello, ").await;
    c.text("world.").await;
    c.send(json!({ "type": "end" })).await;
    let t = c.drain().await;
    // 14 code points: "Hello, world." is 13, spoken as "Hello, world." with the space kept.
    let done = t.of("done");
    assert_eq!(done.len(), 1, "{t:?}");
    let segments = t.of("segment");
    assert!(!segments.is_empty());
    let billed: u64 = segments.iter().map(|v| v["chars"].as_u64().unwrap()).sum();
    assert_eq!(done[0]["chars_billed"], billed);
    assert!(billed >= 12, "billed {billed}");
    assert!(segments.iter().all(|v| v["ttfa_ms"].is_u64()));
    assert!(!t.audio.is_empty());
    assert_eq!(
        t.audio.len(),
        usize::try_from(billed).unwrap() * 1_200 * PCM_BYTES_PER_SAMPLE
    );
    assert_eq!(t.close, Some(CloseCode::Normal));
    let out = s.recorder.settled(1).await;
    assert_eq!(out[0].termination, Termination::Completed);
    assert_eq!(out[0].chars_billed, usize::try_from(billed).unwrap());
}

#[tokio::test]
async fn integration_gateway_ws_opus_binaryframes_areOggPagesThatConcatenate() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({ "format": "opus" })).await;
    c.expect_json("started").await;
    c.text("Hello there, how are you today?").await;
    c.send(json!({ "type": "end" })).await;
    let mut frames = Vec::new();
    loop {
        match c.next(Duration::from_secs(10)).await {
            Seen::Binary(b) => frames.push(b),
            Seen::Close(_) => break,
            Seen::Gone => panic!("timeout"),
            _ => {}
        }
    }
    assert!(frames.len() > 1);
    assert!(
        frames.iter().all(|f| f.starts_with(b"OggS")),
        "page aligned"
    );
    let all: Vec<u8> = frames.concat();
    let find = |needle: &[u8]| all.windows(needle.len()).any(|w| w == needle);
    assert!(find(b"OpusHead") && find(b"OpusTags"));
}

#[tokio::test]
async fn integration_gateway_ws_headerAuth_accepted_andBadHeaderIs401BeforeUpgrade() {
    let s = server().await;
    assert!(Client::connect(s.addr, Some(&token("a"))).await.is_ok());
    let err = Client::connect(s.addr, Some("nope")).await.unwrap_err();
    assert!(err.contains("401"), "{err}");
}

#[tokio::test]
async fn integration_gateway_ws_firstMessageAuth_forBrowsers() {
    let s = server().await;
    let mut c = Client::connect(s.addr, None).await.unwrap();
    c.send(json!({ "type": "auth", "api_key": token("a") }))
        .await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    c.text("Hi.").await;
    c.send(json!({ "type": "end" })).await;
    let t = c.drain().await;
    assert_eq!(t.of("done").len(), 1);
}

#[tokio::test]
async fn integration_gateway_ws_firstMessageAuth_badKey_errorThenCloseNoAudio() {
    let s = server().await;
    let mut c = Client::connect(s.addr, None).await.unwrap();
    c.send(json!({ "type": "auth", "api_key": "wrong" })).await;
    let e = error_of(&mut c).await;
    assert_eq!(e["code"], "invalid_api_key");
    let t = c.drain().await;
    assert!(t.audio.is_empty());
    assert!(s.recorder.begun.lock().unwrap().is_empty());
}

#[tokio::test]
async fn integration_gateway_ws_textBeforeStart_errorThenClose() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.text("hello").await;
    let e = error_of(&mut c).await;
    assert_eq!(e["code"], "invalid_request");
    assert!(!e["message"].as_str().unwrap().contains("hello"));
    assert!(c.drain().await.audio.is_empty());
}

#[tokio::test]
async fn integration_gateway_ws_unknownMessageType_errorThenClose() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    c.send(json!({ "type": "rewind" })).await;
    assert_eq!(error_of(&mut c).await["code"], "invalid_request");
    c.drain().await;
    let out = s.recorder.settled(1).await;
    assert_eq!(out[0].termination, Termination::Aborted);
}

#[tokio::test]
async fn integration_gateway_ws_binaryFrameFromClient_errorThenClose() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    c.ws.send(Message::binary(vec![1, 2, 3])).await.unwrap();
    assert_eq!(error_of(&mut c).await["code"], "invalid_request");
}

#[tokio::test]
async fn integration_gateway_ws_startErrors_useContractCodes_noAudio() {
    let s = server().await;
    for (extra, code) in [
        (json!({ "voice": "no-such" }), "unknown_voice"),
        (json!({ "voice": "hi-f-hidden" }), "unknown_voice"),
        (json!({ "language": "klingon" }), "unsupported_language"),
        (json!({ "language": "en-US" }), "unsupported_language"),
        (json!({ "format": "mp3" }), "invalid_request"),
        (json!({ "pace": 3.0 }), "invalid_request"),
    ] {
        let mut c = Client::authed(s.addr).await;
        c.start(extra.clone()).await;
        let e = error_of(&mut c).await;
        assert_eq!(e["code"], code, "{extra}");
        assert!(c.drain().await.audio.is_empty());
    }
    assert!(s.recorder.begun.lock().unwrap().is_empty());
}

#[tokio::test]
async fn integration_gateway_ws_startTwice_errorThenClose() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    c.start(json!({})).await;
    assert_eq!(error_of(&mut c).await["code"], "invalid_request");
}

#[tokio::test]
async fn integration_gateway_ws_atCapacity_errorFrameCarriesRetryAfter() {
    let s = server().await;
    *s.recorder.deny.lock().unwrap() = Some(
        ApiError::new(ErrorCode::AtCapacity, "The server is at capacity.").with_retry_after(3),
    );
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    let e = error_of(&mut c).await;
    assert_eq!(e["code"], "at_capacity");
    assert_eq!(e["retry_after"], 3);
    let t = c.drain().await;
    assert!(t.audio.is_empty() && t.of("started").is_empty());
}

// ---- buffering ----

/// Segment frames seen so far, without waiting for more than `wait` per frame.
async fn segments_within(c: &mut Client, wait: Duration) -> Vec<u64> {
    let mut chars = Vec::new();
    loop {
        match c.next(wait).await {
            Seen::Json(v) if v["type"] == "segment" => chars.push(v["chars"].as_u64().unwrap()),
            Seen::Json(v) => panic!("unexpected {v}"),
            Seen::Binary(_) | Seen::Ping => {}
            Seen::Gone => return chars,
            Seen::Close(_) => panic!("closed"),
        }
    }
}

#[tokio::test]
async fn integration_gateway_ws_partialword_heldUntilBoundary() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    // "wor" is a partial word after a boundary: only "Hello," may be spoken.
    c.text("Hello, wor").await;
    let first = segments_within(&mut c, Duration::from_millis(400)).await;
    assert_eq!(
        first.iter().sum::<u64>(),
        6,
        "only `Hello,` is spoken: {first:?}"
    );
    // Completing the word is not a boundary either: still nothing.
    c.text("ld and mo").await;
    assert!(segments_within(&mut c, Duration::from_millis(300))
        .await
        .is_empty());
    // Punctuation completes the clause: `world and mo` goes out, as one clause.
    c.text("re, ").await;
    let second = segments_within(&mut c, Duration::from_millis(400)).await;
    assert_eq!(
        second.iter().sum::<u64>(),
        "world and more,".chars().count() as u64
    );
    c.send(json!({ "type": "end" })).await;
    let t = c.drain().await;
    assert_eq!(t.of("done").len(), 1);
}

#[tokio::test]
async fn integration_gateway_ws_decimalPoint_andThousandsComma_doNotSplitNumbers() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    c.text("It costs 1,").await;
    assert!(segments_within(&mut c, Duration::from_millis(300))
        .await
        .is_empty());
    c.text("234.").await;
    assert!(segments_within(&mut c, Duration::from_millis(300))
        .await
        .is_empty());
    c.text("50 rupees. ").await;
    let spoken = segments_within(&mut c, Duration::from_millis(400)).await;
    // The normaliser may split one clause into a short first segment and the rest; what
    // matters is that the numbers were spoken whole, as one clause of 25 code points.
    assert_eq!(
        spoken.iter().sum::<u64>(),
        "It costs 1,234.50 rupees.".chars().count() as u64,
        "one clause: {spoken:?}"
    );
}

#[tokio::test]
async fn integration_gateway_ws_flush_synthesisesbufferedtext() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    c.text("no punctuation here").await;
    assert!(segments_within(&mut c, Duration::from_millis(300))
        .await
        .is_empty());
    c.send(json!({ "type": "flush" })).await;
    let spoken = segments_within(&mut c, Duration::from_millis(500)).await;
    assert_eq!(spoken.iter().sum::<u64>(), 19, "{spoken:?}");
    // The stream stays open after a flush.
    c.text("More. ").await;
    assert!(!segments_within(&mut c, Duration::from_millis(400))
        .await
        .is_empty());
    c.send(json!({ "type": "end" })).await;
    assert_eq!(c.drain().await.of("done").len(), 1);
}

#[tokio::test]
async fn integration_gateway_ws_end_flushesPartialClause() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    c.text("trailing words").await;
    c.send(json!({ "type": "end" })).await;
    let t = c.drain().await;
    assert_eq!(t.of("done")[0]["chars_billed"], 14);
}

#[tokio::test]
async fn integration_gateway_ws_longClauseWithoutPunctuation_releasedAtWordBoundaryCap() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    let words = "word ".repeat(80); // 400 code points, no punctuation
    c.text(&words).await;
    let spoken = segments_within(&mut c, Duration::from_millis(500)).await;
    assert!(!spoken.is_empty(), "the cap releases whole words");
    assert!(spoken.iter().sum::<u64>() < 400);
}

#[tokio::test]
async fn integration_gateway_ws_wordevery50ms_nogapover400ms() {
    let s = server().await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;

    // Twenty words, one every 50 ms, with a clause or sentence end every fourth word.
    let words: Vec<String> = (1..=20)
        .map(|i| match i % 4 {
            0 if i % 8 == 0 => "end. ".to_owned(),
            0 => "stop, ".to_owned(),
            _ => "word ".to_owned(),
        })
        .collect();
    let t0 = Instant::now();
    // (arrival offset, bytes) of audio frames, collected while the sender runs.
    let (mut sink, mut stream) = c.ws.split();
    let reader = tokio::spawn(async move {
        let mut frames: Vec<(Duration, usize)> = Vec::new();
        while let Some(Ok(m)) = stream.next().await {
            match m {
                Message::Binary(b) => frames.push((t0.elapsed(), b.len())),
                Message::Close(_) => break,
                _ => {}
            }
        }
        frames
    });
    let mut boundary_sent: Vec<Duration> = Vec::new();
    for w in &words {
        sink.send(Message::text(
            json!({ "type": "text", "text": w }).to_string(),
        ))
        .await
        .unwrap();
        if !w.starts_with("word") {
            boundary_sent.push(t0.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    sink.send(Message::text(json!({ "type": "end" }).to_string()))
        .await
        .unwrap();
    let frames = reader.await.unwrap();
    assert!(!frames.is_empty());

    // Each clause starts to play within 400 ms of its last word arriving, which is the
    // delay that the text timing does not imply.
    let first_audio = frames[0].0;
    assert!(
        first_audio.saturating_sub(boundary_sent[0]) <= Duration::from_millis(400),
        "first audio {first_audio:?} after first clause end {:?}",
        boundary_sent[0]
    );
    // Play the frames back on a virtual clock: a gap is time with nothing left to play.
    let mut play_end = Duration::ZERO;
    let mut worst = Duration::ZERO;
    for (i, (arrived, bytes)) in frames.iter().enumerate() {
        let duration = Duration::from_secs_f64(*bytes as f64 / PCM_BYTES_PER_SAMPLE as f64 / RATE);
        if i > 0 {
            worst = worst.max(arrived.saturating_sub(play_end));
        }
        play_end = play_end.max(*arrived) + duration;
    }
    assert!(
        worst <= Duration::from_millis(400),
        "longest gap in playback {worst:?}"
    );
}

// ---- limits and timeouts ----

#[tokio::test]
async fn integration_gateway_ws_overCodePointLimit_errorAfterInflightAudio() {
    let s = server_with(FakeConfig::default(), scaled(|l| l.max_chars = 20)).await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    c.text("Ten chars. ").await;
    c.text("This pushes it over the limit. ").await;
    let t = c.drain().await;
    let errors = t.of("error");
    assert_eq!(errors.len(), 1, "{t:?}");
    assert_eq!(errors[0]["code"], "text_too_long");
    assert!(t.of("done").is_empty());
    assert!(
        !t.audio.is_empty(),
        "text accepted before the limit is spoken"
    );
    let out = s.recorder.settled(1).await;
    assert_eq!(out[0].termination, Termination::Completed);
    assert_eq!(out[0].chars_billed, 10);
}

#[tokio::test]
async fn integration_gateway_ws_idleTimeout_closesNormally() {
    let s = server_with(
        FakeConfig::default(),
        scaled(|l| l.idle_timeout = Duration::from_millis(300)),
    )
    .await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    let t0 = Instant::now();
    let t = c.drain().await;
    assert_eq!(t.close, Some(CloseCode::Normal));
    assert!(t0.elapsed() >= Duration::from_millis(250));
    assert!(t0.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn integration_gateway_ws_idleTimeout_alsoBeforeStart() {
    let s = server_with(
        FakeConfig::default(),
        scaled(|l| l.idle_timeout = Duration::from_millis(200)),
    )
    .await;
    let mut c = Client::authed(s.addr).await;
    assert_eq!(c.drain().await.close, Some(CloseCode::Normal));
}

#[tokio::test]
async fn integration_gateway_ws_maxDuration_closesNormally() {
    let s = server_with(
        FakeConfig::default(),
        scaled(|l| {
            l.max_duration = Duration::from_millis(400);
            l.idle_timeout = Duration::from_secs(30);
        }),
    )
    .await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    let t0 = Instant::now();
    c.text("Keep alive. ").await;
    let t = c.drain().await;
    assert_eq!(t.close, Some(CloseCode::Normal));
    assert!(t0.elapsed() >= Duration::from_millis(350));
    assert!(t0.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn integration_gateway_ws_serverPing_sentEveryInterval() {
    let s = server_with(
        FakeConfig::default(),
        scaled(|l| l.ping_interval = Duration::from_millis(100)),
    )
    .await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    let mut pings = 0;
    let t0 = Instant::now();
    while pings < 2 && t0.elapsed() < Duration::from_secs(3) {
        if matches!(c.next(Duration::from_secs(1)).await, Seen::Ping) {
            pings += 1;
        }
    }
    assert_eq!(pings, 2);
}

#[test]
fn unit_gateway_ws_defaultLimits_matchContract() {
    let l = WsLimits::default();
    assert_eq!(l.max_chars, 20_000);
    assert_eq!(l.max_duration, Duration::from_secs(600));
    assert_eq!(l.idle_timeout, Duration::from_secs(30));
    assert_eq!(l.ping_interval, Duration::from_secs(20));
    assert_eq!(l.stall_timeout, Duration::from_secs(30));
}

/// A client that never reads while the server has far more audio than any socket buffer holds.
/// Returns how long the server took to give up and the settled outcome.
async fn stalled_client(stall: Duration) -> (Duration, StreamOutcome, usize) {
    let s = server_with(
        FakeConfig::default(),
        scaled(|l| {
            l.stall_timeout = stall;
            l.idle_timeout = Duration::from_secs(120);
        }),
    )
    .await;
    let mut stalled = Client::authed(s.addr).await;
    stalled.start(json!({})).await;
    stalled.expect_json("started").await;
    // About 19,500 code points: 975 s of PCM, 46 MB, against a few MB of socket buffer.
    let text = "Hello world. ".repeat(1_500);
    let total = text.trim().chars().count();
    stalled.text(&text).await;
    let t0 = Instant::now();

    // Another stream on the same server is not held up by the stalled one.
    let mut other = Client::authed(s.addr).await;
    other.start(json!({})).await;
    other.expect_json("started").await;
    other.text("Still fine. ").await;
    other.send(json!({ "type": "end" })).await;
    assert_eq!(other.drain().await.of("done").len(), 1);

    // The stalled client never reads. Wait for the server to settle it.
    let outcomes = tokio::time::timeout(stall * 6 + Duration::from_secs(5), async {
        loop {
            let all = s.recorder.outcomes.lock().unwrap().clone();
            if all.len() >= 2 {
                return all;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the stalled stream was never closed");
    let elapsed = t0.elapsed();
    let stalled_outcome = outcomes
        .into_iter()
        .find(|o| o.termination != Termination::Completed)
        .expect("one stream did not complete");
    drop(stalled);
    (elapsed, stalled_outcome, total)
}

#[tokio::test]
async fn integration_gateway_ws_clientstopsreading_closesafter30s() {
    // Scaled: the 30 s constant is asserted in `defaultLimits_matchContract`, and the real
    // clock run is `..._realclock` below.
    let stall = Duration::from_millis(500);
    let (elapsed, outcome, total) = stalled_client(stall).await;
    assert!(elapsed >= stall, "closed after {elapsed:?}");
    assert_eq!(outcome.termination, Termination::Disconnected);
    assert!(
        outcome.chars_billed < total,
        "synthesis paused: billed {} of {total}",
        outcome.chars_billed
    );
}

#[tokio::test]
#[ignore = "runs the real 30 s clock; run with --ignored"]
async fn integration_gateway_ws_clientstopsreading_closesafter30s_realclock() {
    let (elapsed, outcome, total) = stalled_client(WsLimits::default().stall_timeout).await;
    assert!(
        elapsed >= Duration::from_secs(30),
        "closed after {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(45),
        "closed after {elapsed:?}"
    );
    assert_eq!(outcome.termination, Termination::Disconnected);
    assert!(outcome.chars_billed < total);
}

#[tokio::test]
async fn integration_gateway_ws_disconnect_billsOnlyDeliveredSegments() {
    let slow = FakeConfig {
        chunk_delay: Duration::from_millis(30),
        ..FakeConfig::default()
    };
    let s = server_with(slow, WsLimits::default()).await;
    let mut c = Client::authed(s.addr).await;
    c.start(json!({})).await;
    c.expect_json("started").await;
    c.text(&"Another sentence here. ".repeat(10)).await;
    c.expect_json("segment").await;
    drop(c);
    let out = s.recorder.settled(1).await;
    assert_eq!(out[0].termination, Termination::Disconnected);
    assert!(out[0].chars_billed > 0 && out[0].chars_billed < 220);
}

// ---- text buffer ----

fn ready(buffer: &mut TextBuffer) -> Option<String> {
    buffer.take_ready()
}

#[test]
fn unit_gateway_ws_textbuffer_boundaries() {
    let mut b = TextBuffer::default();
    b.push("Hel");
    assert_eq!(ready(&mut b), None);
    b.push("lo");
    assert_eq!(ready(&mut b), None);
    b.push("! Next");
    assert_eq!(ready(&mut b).as_deref(), Some("Hello!"));
    assert_eq!(b.take_all().as_deref(), Some("Next"));
    assert_eq!(b.take_all(), None);

    // Hindi danda and a line break end a clause.
    b.push("नमस्ते। दुनिया");
    assert_eq!(ready(&mut b).as_deref(), Some("नमस्ते।"));
    b.push("\nrest");
    assert_eq!(ready(&mut b).as_deref(), Some("दुनिया"));

    // A comma, period or colon ends a clause only when whitespace follows it.
    let mut b = TextBuffer::default();
    b.push("3.14 and 1,000 at 10:30 on a.b,");
    assert_eq!(ready(&mut b), None);
    b.push(" then");
    assert_eq!(
        ready(&mut b).as_deref(),
        Some("3.14 and 1,000 at 10:30 on a.b,")
    );
}

#[test]
fn unit_gateway_ws_textbuffer_capReleasesWholeWordsOnly() {
    let mut b = TextBuffer::default();
    b.push(&"abcd ".repeat(60)); // 300 cp, no boundary
    let out = ready(&mut b).unwrap();
    assert!(
        out.chars().count() <= 300 && out.ends_with("abcd"),
        "{out:?}"
    );
    assert!(b.len() < 300);
    // One endless word is never cut.
    let mut b = TextBuffer::default();
    b.push(&"x".repeat(500));
    assert_eq!(ready(&mut b), None);
    assert_eq!(b.len(), 500);
}
