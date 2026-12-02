//! `POST /v1/speech` (ARCHITECTURE sections 4.1 and 11.1).
//!
//! STUB for the test-first commit: every request answers 503 until the handler lands.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use axum::{
    body::Bytes, extract::rejection::BytesRejection, extract::State, response::IntoResponse,
    response::Response, Extension,
};

use crate::auth::Principal;
use crate::errors::{ApiError, ErrorCode};
use crate::rest::AppState;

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

/// What a policy learns about a request before audio starts.
#[derive(Debug, Clone, Copy)]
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

/// Serves `POST /v1/speech`.
pub async fn speech(
    State(_state): State<AppState>,
    Extension(_principal): Extension<Principal>,
    _body: Result<Bytes, BytesRejection>,
) -> Response {
    ApiError::new(ErrorCode::EngineUnavailable, "not implemented").into_response()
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
    use yuyin_gateway::pipeline::{Pipeline, PipelineConfig};
    use crate::rest::{router, test_support::{token, TableVerifier}, AppState};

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

    /// 12 code points: "नमस्ते दुनिया" is 6 + 1 + 5.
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
    async fn integration_gateway_speech_eachErrorCode_returnsContractedResponse() {
        use crate::errors::ErrorCode as E;
        let secret = "SECRETWORDXYZ";
        let rig = Rig::fake(FakeConfig::default());
        let too_long = request(&"a".repeat(5001), &json!({}));
        let oversized = request(&"a".repeat(70_000), &json!({}));
        let cases: Vec<(&str, String, StatusCode, &str)> = vec![
            ("malformed json", "{".into(), StatusCode::BAD_REQUEST, "invalid_request"),
            ("missing text", r#"{"voice":"hi-f-one"}"#.into(), StatusCode::BAD_REQUEST, "invalid_request"),
            ("empty text", request("", &json!({})), StatusCode::BAD_REQUEST, "invalid_request"),
            ("bad format", request(secret, &json!({"format":"mp3"})), StatusCode::BAD_REQUEST, "invalid_request"),
            ("pace low", request(secret, &json!({"pace":0.4})), StatusCode::BAD_REQUEST, "invalid_request"),
            ("pace high", request(secret, &json!({"pace":2.1})), StatusCode::BAD_REQUEST, "invalid_request"),
            ("too long", too_long, StatusCode::PAYLOAD_TOO_LARGE, "text_too_long"),
            ("body too large", oversized, StatusCode::PAYLOAD_TOO_LARGE, "text_too_long"),
            ("unknown voice", json!({"text": secret, "voice": "nope"}).to_string(), StatusCode::UNPROCESSABLE_ENTITY, "unknown_voice"),
            ("hidden voice", json!({"text": secret, "voice": "hi-f-hidden"}).to_string(), StatusCode::UNPROCESSABLE_ENTITY, "unknown_voice"),
            ("dev voice off", json!({"text": secret, "voice": "fake-hi"}).to_string(), StatusCode::UNPROCESSABLE_ENTITY, "unknown_voice"),
            ("bad language", request(secret, &json!({"language":"fr"})), StatusCode::UNPROCESSABLE_ENTITY, "unsupported_language"),
            ("voice lacks language", request(secret, &json!({"language":"en-US"})), StatusCode::UNPROCESSABLE_ENTITY, "unsupported_language"),
            ("engine voice missing", json!({"text": secret, "voice": "hi-f-broken"}).to_string(), StatusCode::SERVICE_UNAVAILABLE, "engine_unavailable"),
        ];
        for (name, body, status, code) in cases {
            let (got, _, v) = json_of(rig.post(&body, false).await).await;
            assert_eq!(got, status, "{name}");
            assert_eq!(v["error"]["code"], code, "{name}");
            assert!(v["error"]["request_id"].as_str().unwrap().starts_with("req_"), "{name}");
            assert!(!v.to_string().contains(secret), "{name} echoed the text");
        }
        // 401 without or with a wrong key.
        let (status, _, v) = json_of(rig.post_as(None, &request(HINDI, &json!({})), false).await).await;
        assert_eq!((status, &v["error"]["code"]), (StatusCode::UNAUTHORIZED, &json!("invalid_api_key")));
        // Errors from the policy: 402, 403 (two codes), 503 at_capacity with Retry-After.
        let injected = [
            (E::InsufficientCredits, StatusCode::PAYMENT_REQUIRED, "insufficient_credits", None),
            (E::KeyRestricted, StatusCode::FORBIDDEN, "key_restricted", None),
            (E::OrgSuspended, StatusCode::FORBIDDEN, "org_suspended", None),
            (E::AtCapacity, StatusCode::SERVICE_UNAVAILABLE, "at_capacity", Some(3_u64)),
        ];
        for (code, status, wire, retry) in injected {
            let mut error = ApiError::new(code, "Refused.");
            if let Some(s) = retry {
                error = error.with_retry_after(s);
            }
            *rig.recorder.deny.lock().unwrap() = Some(error);
            let (got, headers, v) = json_of(rig.post(&request(secret, &json!({})), false).await).await;
            assert_eq!(got, status, "{wire}");
            assert_eq!(v["error"]["code"], wire);
            assert_eq!(headers.get("retry-after").is_some(), retry.is_some(), "{wire}");
            assert!(!v.to_string().contains(secret));
        }
        *rig.recorder.deny.lock().unwrap() = None;
        // 429: the 21st call within a second (PRD FR-019: 20 per second per key).
        let rig = Rig::fake(FakeConfig::default());
        let b = token("b");
        let mut last = StatusCode::OK;
        let mut retry_after = None;
        for _ in 0..21 {
            let res = rig.post_as(Some(&b), &request("hi", &json!({})), false).await;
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
        assert_eq!(h["x-yuyin-chars"], "12");
        assert_eq!(h["trailer"], "x-yuyin-chars-billed, x-yuyin-ttfa-ms");
        let collected = res.into_body().collect().await.unwrap();
        let trailers = collected.trailers().cloned().unwrap();
        assert_eq!(trailers["x-yuyin-chars-billed"], "12");
        let ttfa: u64 = trailers["x-yuyin-ttfa-ms"].to_str().unwrap().parse().unwrap();
        assert!(ttfa < 5_000, "{ttfa}");
        assert!(!collected.to_bytes().is_empty());
        let outcomes = rig.recorder.settled(1).await;
        assert_eq!(outcomes[0].termination, Termination::Completed);
        assert_eq!((outcomes[0].chars_reserved, outcomes[0].chars_billed), (12, 12));
        // A generated request id is used when the caller sends none.
        let res = rig.post(&request(HINDI, &json!({})), false).await;
        assert!(res.headers()["x-request-id"].to_str().unwrap().starts_with("req_"));
    }

    #[tokio::test]
    async fn integration_gateway_speech_formats_pcmandwav_contenttypeandsize() {
        let rig = Rig::fake(FakeConfig::default());
        // 12 code points at 50 ms is 0.6 s: 14,400 samples, 28,800 bytes of s16le.
        let res = rig.post(&request(HINDI, &json!({"format":"pcm"})), false).await;
        assert_eq!(res.headers()["content-type"], "audio/pcm;rate=24000");
        assert_eq!(res.into_body().collect().await.unwrap().to_bytes().len(), 28_800);
        let res = rig.post(&request(HINDI, &json!({"format":"wav"})), false).await;
        assert_eq!(res.headers()["content-type"], "audio/wav");
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(bytes.len(), 44 + 28_800);
    }

    #[tokio::test]
    async fn integration_gateway_speech_headers_sentafterfirstchunkor300ms() {
        // Slow engine: the first chunk takes 700 ms, so the status line waits for the 300 ms cap.
        let rig = Rig::fake(slow(700));
        let started = Instant::now();
        let res = rig.post(&request(HINDI, &json!({"format":"pcm"})), false).await;
        let waited = started.elapsed();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(waited >= Duration::from_millis(290), "{waited:?}");
        assert!(waited < Duration::from_millis(650), "{waited:?}");
        drop(res);
        // Fast engine: the status line goes out with the first chunk, long before 300 ms.
        let rig = Rig::fake(FakeConfig::default());
        let started = Instant::now();
        let res = rig.post(&request(HINDI, &json!({"format":"pcm"})), false).await;
        assert!(started.elapsed() < Duration::from_millis(290), "{:?}", started.elapsed());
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
        let res = rig.post(&request(&text, &json!({"format":"pcm"})), true).await;
        assert_eq!(res.status(), StatusCode::OK);
        let reserved: usize = res.headers()["x-yuyin-chars"].to_str().unwrap().parse().unwrap();
        // The body ends in an error, never in a clean end, and carries no trailers.
        assert!(res.into_body().collect().await.is_err());
        let outcomes = rig.recorder.settled(1).await;
        assert_eq!(outcomes[0].termination, Termination::Aborted);
        assert_eq!(outcomes[0].chars_reserved, reserved);
        assert!(outcomes[0].chars_billed > 0 && outcomes[0].chars_billed < reserved, "{outcomes:?}");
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
        let (status, headers, v) = json_of(rig.post(&request(HINDI, &json!({})), false).await).await;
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
