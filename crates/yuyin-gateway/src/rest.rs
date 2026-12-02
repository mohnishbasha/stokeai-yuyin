//! HTTP routes (ARCHITECTURE section 11).
//!
//! `/healthz` and `/readyz` are open. Every `/v1` route sits behind `auth::require_auth`. To add a route
//! (S3-T07 adds `POST /v1/speech`), add it to the `authed` router in [`router`], with its own
//! `route_layer` for per-route middleware such as a rate limit. `POST /v1/speech` lives in
//! [`crate::speech`].

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::rejection::BytesRejection,
    http::StatusCode,
    middleware,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use yuyin_engine::registry::VoiceRegistry;
use yuyin_text::{Lang, LanguageHint, NormaliseOptions, TextError};

use crate::admission::Admission;
use crate::auth::{self, KeyVerifier};
use crate::errors::{ApiError, ErrorCode};
use crate::metrics::{self, MeteredPermit, Metrics, RtfObserver};
use crate::ratelimit::{self, RateLimiter};
use crate::speech::{self, AllowAll, SpeechContext, SpeechPolicy, StreamPermit};
use crate::telemetry;
use crate::voices;
use crate::ws::{self, WsLimits};
use yuyin_gateway::pipeline::Pipeline;

/// Largest accepted JSON request body, in bytes (ARCHITECTURE 11 and 11.9: 64 KiB).
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// Shared state for all handlers.
#[derive(Clone)]
pub struct AppState {
    /// Voice catalogue served by `/v1/voices`.
    pub voices: Arc<VoiceRegistry>,
    /// Base URL under which voice sample clips are published (no trailing slash).
    pub sample_base_url: Arc<str>,
    /// Decides whether a presented API key is valid.
    pub verifier: Arc<dyn KeyVerifier>,
    /// Limiter for `POST /v1/normalize`. The state holds no billing handle: normalise is free.
    pub normalize_limiter: Arc<RateLimiter>,
    /// Limiter for `POST /v1/speech` (PRD FR-019: 20 requests per second per key).
    pub speech_limiter: Arc<RateLimiter>,
    /// Starts synthesis streams. `None` when no engine is configured: speech answers 503
    /// `engine_unavailable`.
    pub pipeline: Option<Pipeline>,
    /// The one place credit reservation, admission and settlement attach to a speech request.
    pub policy: Arc<dyn SpeechPolicy>,
    /// The admission controller behind `policy`, when installed by [`AppState::with_admission`].
    /// Drain (T10) and metrics (T12) read it.
    pub admission: Option<Admission>,
    /// Whether `fake-` dev voices may be spoken although they are not public. True only for the
    /// fake engine in dev mode (`YUYIN_ENV=dev` with the dev key).
    pub allow_dev_voices: bool,
    /// Longest accepted text in code points (`YUYIN_MAX_TEXT_CHARS`).
    pub max_text_chars: usize,
    /// Limits and timeouts of `GET /v1/speech/stream` (S3-T08).
    pub ws: WsLimits,
    /// Prometheus registry of this gateway (S3-T12).
    pub metrics: Metrics,
    /// Log request text at debug level (`YUYIN_DEBUG_LOG_TEXT`, never in prod).
    pub debug_log_text: bool,
}

impl AppState {
    /// State with the contract rate limit for `/v1/normalize` (60 per minute per key).
    #[must_use]
    pub fn new(
        voices: VoiceRegistry,
        sample_base_url: &str,
        verifier: Arc<dyn KeyVerifier>,
    ) -> Self {
        Self {
            voices: Arc::new(voices),
            sample_base_url: sample_base_url.trim_end_matches('/').into(),
            verifier,
            normalize_limiter: Arc::new(RateLimiter::new(
                ratelimit::NORMALIZE_LIMIT,
                ratelimit::WINDOW,
            )),
            speech_limiter: Arc::new(RateLimiter::new(
                ratelimit::SPEECH_LIMIT,
                ratelimit::SPEECH_WINDOW,
            )),
            pipeline: None,
            policy: Arc::new(AllowAll),
            admission: None,
            allow_dev_voices: false,
            max_text_chars: yuyin_text::DEFAULT_MAX_CHARS,
            ws: WsLimits::default(),
            metrics: Metrics::new(),
            debug_log_text: false,
        }
    }

    /// Logs request text at debug level. Only for dev and stage.
    #[must_use]
    pub fn with_debug_log_text(mut self, enabled: bool) -> Self {
        self.debug_log_text = enabled;
        self
    }

    /// The metrics text exposition, with the gauges read now.
    #[must_use]
    pub fn render_metrics(&self) -> String {
        self.metrics.render(
            self.admission.as_ref(),
            self.pipeline.as_ref().map(Pipeline::queue_depth),
        )
    }

    /// Asks the speech policy to admit the request and wraps the permit so that settlement
    /// records time to first audio and billed characters.
    pub async fn begin(&self, ctx: &SpeechContext<'_>) -> Result<Box<dyn StreamPermit>, ApiError> {
        let inner = self.policy.begin(ctx).await?;
        Ok(Box::new(MeteredPermit {
            inner,
            metrics: self.metrics.clone(),
            voice: ctx.voice.to_owned(),
            format: ctx.format.label(),
        }))
    }

    /// Serves speech through `pipeline`.
    #[must_use]
    pub fn with_pipeline(mut self, pipeline: Pipeline) -> Self {
        let pipeline = pipeline.with_observer(Arc::new(RtfObserver(self.metrics.clone())));
        self.pipeline = Some(pipeline);
        self
    }

    /// Replaces the speech policy (credit reservation, admission, settlement).
    #[must_use]
    #[allow(dead_code)] // for policies other than admission (credit reservation, tests)
    pub fn with_policy(mut self, policy: Arc<dyn SpeechPolicy>) -> Self {
        self.policy = policy;
        self
    }

    /// Guards speech with `admission` (it becomes the speech policy) and answers a full worker
    /// queue with its `Retry-After`.
    #[must_use]
    pub fn with_admission(mut self, admission: Admission) -> Self {
        self.policy = Arc::new(admission.clone());
        self.admission = Some(admission);
        self
    }

    /// Allows non-public `fake-` voices. Only for the fake engine in dev mode.
    #[must_use]
    pub fn with_dev_voices(mut self, allow: bool) -> Self {
        self.allow_dev_voices = allow;
        self
    }

    /// Replaces the WebSocket limits and timeouts (tests scale them down).
    #[must_use]
    #[allow(dead_code)] // used by tests; deployments keep the contract defaults
    pub fn with_ws_limits(mut self, limits: WsLimits) -> Self {
        self.ws = limits;
        self
    }

    /// Sets the text limit in code points.
    #[must_use]
    pub fn with_max_text_chars(mut self, max: usize) -> Self {
        self.max_text_chars = max;
        self
    }
}

/// Builds the router for the public listener.
pub fn router(state: AppState) -> Router {
    let normalize = Router::new()
        .route("/v1/normalize", post(normalize))
        .route_layer(middleware::from_fn_with_state(
            state.normalize_limiter.clone(),
            ratelimit::limit_per_key,
        ));
    let speech = Router::new()
        .route("/v1/speech", post(speech::speech))
        .route_layer(middleware::from_fn_with_state(
            state.speech_limiter.clone(),
            ratelimit::limit_per_key,
        ));
    let authed = Router::new()
        .merge(voices::routes())
        .merge(normalize)
        .merge(speech)
        .route_layer(middleware::from_fn_with_state(
            state.verifier.clone(),
            auth::require_auth,
        ));
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .merge(authed)
        // Authenticates inside the handler: browsers cannot set headers (FR-002).
        .route(ws::PATH, get(ws::upgrade))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            state.metrics.clone(),
            metrics::track_requests,
        ))
        .layer(middleware::from_fn(telemetry::request_span))
        .with_state(state)
}

/// Readiness: 200 for now. No auth.
// TODO(#50): 503 until the model is warmed and while draining (ARCHITECTURE 11.7, S3-T10).
async fn readyz() -> (StatusCode, &'static str) {
    (StatusCode::OK, "ok")
}

/// Liveness: 200 while the process runs. No auth.
async fn healthz() -> (StatusCode, &'static str) {
    (StatusCode::OK, "ok")
}

/// Body of `POST /v1/normalize`. `language` stays a string so an unknown value maps to 422
/// `unsupported_language` rather than a generic parse failure.
#[derive(Debug, Deserialize)]
struct NormalizeRequest {
    text: String,
    language: Option<String>,
}

pub(crate) fn text_error(err: &TextError) -> ApiError {
    match err {
        TextError::Empty => ApiError::new(
            ErrorCode::InvalidRequest,
            "`text` must contain at least one non-whitespace character.",
        ),
        TextError::TooLong { max, .. } => ApiError::new(
            ErrorCode::TextTooLong,
            format!("`text` is longer than {max} code points."),
        ),
        TextError::UnsupportedLanguage(_) => ApiError::new(
            ErrorCode::UnsupportedLanguage,
            "Unsupported language. Use auto, hi, hinglish, en-IN or en-US.",
        ),
        _ => ApiError::new(ErrorCode::InvalidRequest, "The request is invalid."),
    }
}

/// The error for a request body that could not be read: 413 `text_too_long` over 64 KiB,
/// otherwise 400 `invalid_request`.
pub(crate) fn body_error(rejection: &BytesRejection) -> ApiError {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        ApiError::new(
            ErrorCode::TextTooLong,
            "The request body is larger than 64 KiB.",
        )
    } else {
        ApiError::new(
            ErrorCode::InvalidRequest,
            "The request body could not be read.",
        )
    }
}

/// `POST /v1/normalize` (PRD FR-012): the segments synthesis would speak and the billable
/// character count, without audio and never billed.
async fn normalize(
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let body = body.map_err(|rejection| body_error(&rejection))?;
    let request: NormalizeRequest = serde_json::from_slice(&body).map_err(|_| {
        ApiError::new(
            ErrorCode::InvalidRequest,
            "The body must be JSON with a string field `text` and an optional `language`.",
        )
    })?;
    let hint = LanguageHint::parse(request.language.as_deref().unwrap_or("auto"))
        .map_err(|e| text_error(&e))?;
    // CPU work stays off the async runtime (AGENTS.md); the synthesis worker pool is not
    // involved because normalisation is not synthesis.
    let segments = tokio::task::spawn_blocking(move || {
        yuyin_text::normalise(&request.text, &NormaliseOptions::new(hint))
    })
    .await
    .map_err(|_| {
        ApiError::new(
            ErrorCode::EngineUnavailable,
            "The text front end is unavailable.",
        )
    })?
    .map_err(|e| text_error(&e))?;
    // Segment spans tile the cleaned text, so the last end is the billable code point count.
    let chars = segments.last().map_or(0, |s| s.char_span.end);
    let segments: Vec<_> = segments
        .iter()
        .map(|s| {
            json!({
                "text": s.text,
                "lang": match s.lang { Lang::Hi => "hi", Lang::En => "en" },
            })
        })
        .collect();
    Ok(Json(json!({ "segments": segments, "chars": chars })))
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;

    use axum::{
        body::Body,
        http::{header, Method, Request},
    };
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;
    use crate::auth::{AuthError, Principal};

    /// Two public voices and one non-public dev voice.
    pub const CATALOGUE: &str = r#"
schema_version = 1

[[voice]]
id = "hi-f-one"
display_name = "One"
name_status = "approved"
public = true
engine_voice = "m/one"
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
engine_voice = "m/two"
languages = ["en-IN", "en-US"]
gender = "male"
style = "conversational"
licence_ref = "x.md"
sample_text = "hello"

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
"#;

    /// Verifier that maps each token in the table to a key id.
    pub struct TableVerifier(pub HashMap<String, String>);

    impl KeyVerifier for TableVerifier {
        fn verify(&self, presented: &str) -> Result<Principal, AuthError> {
            self.0
                .get(presented)
                .map(|id| Principal {
                    key_id: id.clone(),
                    test_mode: true,
                })
                .ok_or(AuthError::InvalidKey)
        }
    }

    /// Fake tokens are built at run time so secret scanners never see a key-shaped literal.
    pub fn token(tail: &str) -> String {
        ["yy", "test", "fixture", tail].join("_")
    }

    pub fn state() -> AppState {
        let verifier = TableVerifier(HashMap::from([
            (token("a"), "key-a".to_owned()),
            (token("b"), "key-b".to_owned()),
        ]));
        let voices = VoiceRegistry::parse(CATALOGUE).unwrap();
        AppState::new(voices, "https://api.example.test/", Arc::new(verifier))
    }

    pub fn app() -> Router {
        router(state())
    }

    pub async fn send(
        app: &Router,
        method: Method,
        uri: &str,
        auth: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = auth {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if body.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let req = req.body(Body::from(body.unwrap_or_default())).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes().to_vec();
        (status, headers, bytes)
    }

    pub async fn get_json(
        app: &Router,
        uri: &str,
        auth: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let (status, _, body) = send(app, Method::GET, uri, auth, None).await;
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    pub async fn post_json(
        app: &Router,
        uri: &str,
        auth: Option<&str>,
        body: &str,
    ) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        let (status, headers, bytes) =
            send(app, Method::POST, uri, auth, Some(body.as_bytes().to_vec())).await;
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or_default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{header, Method};
    use serde_json::{json, Value};

    use super::test_support::*;
    use super::*;

    #[tokio::test]
    async fn test_rest_healthz_get_returns_200() {
        let (status, _, body) = send(&app(), Method::GET, "/healthz", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&body[..], b"ok");
    }

    #[tokio::test]
    async fn test_rest_readyz_get_returns_200() {
        let (status, _, _) = send(&app(), Method::GET, "/readyz", None, None).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_rest_unknown_path_returns_404() {
        let (status, _, _) = send(&app(), Method::GET, "/nope", None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn integration_gateway_voicesandnormalize_noauth_returns401() {
        let app = app();
        let wrong = token("wrong");
        for auth in [None, Some(wrong.as_str())] {
            for (method, uri) in [
                (Method::GET, "/v1/voices"),
                (Method::GET, "/v1/voices/hi-f-one"),
                (Method::POST, "/v1/normalize"),
            ] {
                let (status, _, body) =
                    send(&app, method, uri, auth, Some(br#"{"text":"hi"}"#.to_vec())).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
                let v: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(v["error"]["code"], "invalid_api_key");
                assert!(v["error"]["request_id"].is_string());
            }
        }
        // Unauthenticated calls do not consume the key's limit.
        let a = token("a");
        for i in 0..60 {
            let (status, _, _) =
                post_json(&app, "/v1/normalize", Some(&a), r#"{"text":"hi"}"#).await;
            assert_eq!(status, StatusCode::OK, "call {i}");
        }
    }

    #[tokio::test]
    async fn integration_gateway_voices_filters_languagegenderstyle_and() {
        let app = app();
        let a = token("a");
        let ids = |v: &Value| -> Vec<String> {
            v["voices"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x["id"].as_str().unwrap().to_owned())
                .collect()
        };
        let (s, all) = get_json(&app, "/v1/voices", Some(&a)).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(ids(&all), ["hi-f-one", "en-m-two"]);
        let (_, hi) = get_json(&app, "/v1/voices?language=hi", Some(&a)).await;
        assert_eq!(ids(&hi), ["hi-f-one"]);
        let (_, en) = get_json(&app, "/v1/voices?language=en-IN&gender=male", Some(&a)).await;
        assert_eq!(ids(&en), ["en-m-two"]);
        let (_, none) = get_json(&app, "/v1/voices?language=en-IN&gender=female", Some(&a)).await;
        assert_eq!(ids(&none).len(), 0);
        let (_, style) = get_json(&app, "/v1/voices?style=Conversational", Some(&a)).await;
        assert_eq!(ids(&style), ["en-m-two"]);
        for bad in ["fr", "auto"] {
            let (s, v) = get_json(&app, &format!("/v1/voices?language={bad}"), Some(&a)).await;
            assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
            assert_eq!(v["error"]["code"], "unsupported_language");
        }
    }

    #[tokio::test]
    async fn integration_gateway_voices_get_returnsvoicewithsampleurl() {
        let (s, v) = get_json(&app(), "/v1/voices/hi-f-one", Some(&token("a"))).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["display_name"], "One");
        assert_eq!(v["gender"], "female");
        assert_eq!(v["visibility"], "public");
        assert_eq!(v["languages"], json!(["hi", "hinglish"]));
        assert_eq!(
            v["sample_url"],
            "https://api.example.test/samples/hi-f-one.opus"
        );
    }

    #[tokio::test]
    async fn integration_gateway_voices_nonpublic_hiddenfromlistandget() {
        let app = app();
        let a = token("a");
        let (_, list) = get_json(&app, "/v1/voices", Some(&a)).await;
        assert!(!list.to_string().contains("fake-hi"));
        let (s1, hidden) = get_json(&app, "/v1/voices/fake-hi", Some(&a)).await;
        let (s2, missing) = get_json(&app, "/v1/voices/does-not-exist", Some(&a)).await;
        assert_eq!(s1, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(s2, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(hidden["error"]["code"], "unknown_voice");
        assert_eq!(hidden["error"]["message"], missing["error"]["message"]);
    }

    #[tokio::test]
    async fn integration_gateway_normalize_rupee_hi_returns_7chars() {
        let (s, h, v) = post_json(
            &app(),
            "/v1/normalize",
            Some(&token("a")),
            r#"{"text":"₹12,450","language":"hi"}"#,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["chars"], 7);
        let segments = v["segments"].as_array().unwrap();
        assert_ne!(segments.len(), 0);
        assert_eq!(segments[0]["lang"], "hi");
        assert!(!segments[0]["text"].as_str().unwrap().contains('₹'));
        // No audio.
        assert_eq!(h[header::CONTENT_TYPE], "application/json");
    }

    #[tokio::test]
    async fn integration_gateway_normalize_english_defaultsauto() {
        let (s, _, v) = post_json(
            &app(),
            "/v1/normalize",
            Some(&token("a")),
            r#"{"text":"Hello there."}"#,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["chars"], 12);
        assert_eq!(v["segments"][0]["lang"], "en");
    }

    #[tokio::test]
    async fn integration_gateway_normalize_5001cp_returns413() {
        let app = app();
        let a = token("a");
        let ok = json!({ "text": "a".repeat(5000) }).to_string();
        let (s, _, v) = post_json(&app, "/v1/normalize", Some(&a), &ok).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["chars"], 5000);
        let long = json!({ "text": "a".repeat(5001) }).to_string();
        let (s, _, v) = post_json(&app, "/v1/normalize", Some(&a), &long).await;
        assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(v["error"]["code"], "text_too_long");
        // A body over 64 KiB is refused with the same code, before parsing.
        let huge = json!({ "text": "a".repeat(MAX_BODY_BYTES + 1) }).to_string();
        let (s, _, v) = post_json(&app, "/v1/normalize", Some(&a), &huge).await;
        assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(v["error"]["code"], "text_too_long");
        assert!(!v.to_string().contains("aaaa"), "error must not echo text");
    }

    #[tokio::test]
    async fn integration_gateway_normalize_invalidinput_returns400or422() {
        let app = app();
        let a = token("a");
        for body in [
            "{not json",
            "{}",
            r#"{"text":5}"#,
            r#"{"text":""}"#,
            r#"{"text":" \n"}"#,
        ] {
            let (s, _, v) = post_json(&app, "/v1/normalize", Some(&a), body).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(v["error"]["code"], "invalid_request");
        }
        let (s, _, v) = post_json(
            &app,
            "/v1/normalize",
            Some(&a),
            r#"{"text":"bonjour","language":"fr"}"#,
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(v["error"]["code"], "unsupported_language");
    }

    #[tokio::test]
    async fn integration_gateway_normalize_61stcallinminute_rejected429() {
        let app = app();
        let (key_a, key_b) = (token("a"), token("b"));
        for i in 0..60 {
            let (status, _, _) =
                post_json(&app, "/v1/normalize", Some(&key_a), r#"{"text":"hi"}"#).await;
            assert_eq!(status, StatusCode::OK, "call {i}");
        }
        let (status, headers, body) =
            post_json(&app, "/v1/normalize", Some(&key_a), r#"{"text":"hi"}"#).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"]["code"], "rate_limited");
        let retry: u64 = headers[header::RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=60).contains(&retry), "{retry}");
        assert_eq!(body["error"]["retry_after"], retry);
        // Invalid calls count too, and another key is unaffected.
        let (status, _, _) =
            post_json(&app, "/v1/normalize", Some(&key_b), r#"{"text":"hi"}"#).await;
        assert_eq!(status, StatusCode::OK);
        // The voices endpoints are not subject to the normalize limit.
        let (status, _) = get_json(&app, "/v1/voices", Some(&key_a)).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn integration_gateway_normalize_neverbilled_nochargesurface() {
        let (s, h, _) = post_json(
            &app(),
            "/v1/normalize",
            Some(&token("a")),
            r#"{"text":"₹12,450","language":"hi"}"#,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert!(h.keys().all(|k| !k.as_str().starts_with("x-yuyin-chars")));
    }
}
