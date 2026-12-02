//! Scenarios of S3-T12: logs without request text, the metrics scrape, trace spans and the
//! request id in JSON logs (`docs/TEST_PLAN.md` RS-28 to RS-30, RS-59 to RS-63, AD-11, AD-14,
//! AD-16).
//!
//! Log and span capture is process-wide (see `telemetry::testing`) because spans and events
//! also come from worker and blocking threads. Every test uses text markers of its own, so
//! parallel tests do not see each other's text.
#![allow(
    non_snake_case,
    reason = "test names follow docs/SPRINT_PLAN.md S3-T12 exactly"
)]

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;
use yuyin_engine::fake::{FakeConfig, FakeEngine};
use yuyin_engine::pool::{PoolConfig, WorkerPool};
use yuyin_engine::registry::VoiceRegistry;
use yuyin_engine::traits::SynthesisEngine;
use yuyin_gateway::pipeline::{Pipeline, PipelineConfig};

use crate::admission::Admission;
use crate::rest::test_support::{token, TableVerifier};
use crate::rest::{router, AppState};
use crate::speech::test_support::{Flaky, CATALOGUE, FAIL_WORD};
use crate::{metrics, telemetry};

struct Rig {
    state: AppState,
    admission: Admission,
    pool: Option<WorkerPool>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        // A worker blocked on an unread stream would make the pool join hang, and a failed
        // test must report instead. Leaking the pool of a failed test is fine.
        if std::thread::panicking() {
            std::mem::forget(self.pool.take());
        }
    }
}

impl Rig {
    fn new(capacity: usize, debug_text: bool) -> Self {
        telemetry::testing::install();
        let engine: Arc<dyn SynthesisEngine> =
            Arc::new(Flaky(FakeEngine::new(FakeConfig::default())));
        let mut config = PoolConfig::new(2).with_queue_capacity(32);
        config.pin_cores = false;
        let pool = WorkerPool::start(engine, config).unwrap();
        let verifier = TableVerifier(HashMap::from([(token("a"), "key-a".to_owned())]));
        let admission = Admission::new(capacity);
        let state = AppState::new(
            VoiceRegistry::parse(CATALOGUE).unwrap(),
            "https://api.example.test/",
            Arc::new(verifier),
        )
        .with_pipeline(Pipeline::new(
            pool.handle().clone(),
            PipelineConfig::default(),
        ))
        .with_admission(admission.clone())
        .with_debug_log_text(debug_text);
        Self {
            state,
            admission,
            pool: Some(pool),
        }
    }

    fn app(&self) -> Router {
        router(self.state.clone())
    }

    async fn post(&self, body: &Value) -> axum::response::Response {
        self.post_raw(&body.to_string()).await
    }

    async fn post_raw(&self, body: &str) -> axum::response::Response {
        let req = Request::builder()
            .method("POST")
            .uri("/v1/speech")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {}", token("a")))
            .body(Body::from(body.to_owned()))
            .unwrap();
        self.app().oneshot(req).await.unwrap()
    }

    /// The internal metrics endpoint, as the scrape sees it.
    async fn scrape(&self) -> String {
        let req = Request::builder()
            .uri("/metrics")
            .body(Body::empty())
            .unwrap();
        let res = metrics::router(self.state.clone())
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// Scrapes until `ready` holds (settling happens after the body ends) or fails after 5 s.
    async fn scrape_until(&self, ready: impl Fn(&str) -> bool) -> String {
        for _ in 0..500 {
            let body = self.scrape().await;
            if ready(&body) {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("metrics never became ready:\n{}", self.scrape().await);
    }

    /// Waits until every stream has released its permit, so no worker is left blocked on an
    /// unread stream when the pool is dropped.
    async fn idle(&self) {
        for _ in 0..500 {
            if self.admission.snapshot().active == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("streams still active");
    }

    async fn serve(&self) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = self.app();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }
}

async fn read_all(res: axum::response::Response) -> Vec<u8> {
    res.into_body().collect().await.unwrap().to_bytes().to_vec()
}

/// A WebSocket session: start, send `chunks`, end, read to the close. Returns the JSON frames.
async fn ws_session(addr: SocketAddr, start: &Value, chunks: &[&str]) -> Vec<Value> {
    let mut request = format!("ws://{addr}/v1/speech/stream")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", token("a")).parse().unwrap(),
    );
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut ws, _) = tokio_tungstenite::client_async(request, stream)
        .await
        .unwrap();
    ws.send(Message::text(start.to_string())).await.unwrap();
    for chunk in chunks {
        let frame = json!({ "type": "text", "text": chunk });
        // The server may already have closed after an error frame.
        let _ = ws.send(Message::text(frame.to_string())).await;
    }
    let _ = ws
        .send(Message::text(json!({ "type": "end" }).to_string()))
        .await;
    let mut frames = Vec::new();
    while let Ok(Some(Ok(message))) = tokio::time::timeout(Duration::from_secs(10), ws.next()).await
    {
        match message {
            Message::Text(text) => frames.push(serde_json::from_str(text.as_str()).unwrap()),
            Message::Close(_) => break,
            _ => {}
        }
    }
    frames
}

/// Lines of the exposition that belong to series `name` (`name{` or `name `).
fn series<'a>(body: &'a str, name: &str) -> Vec<&'a str> {
    body.lines()
        .filter(|l| {
            l.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('{') || rest.starts_with(' '))
        })
        .collect()
}

/// The value of the first series line of `name` that has every label in `labels`.
fn value_of(body: &str, name: &str, labels: &[&str]) -> Option<f64> {
    series(body, name)
        .into_iter()
        .find(|l| labels.iter().all(|label| l.contains(label)))
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse().ok())
}

fn long_text() -> String {
    "नमस्ते दुनिया, यह एक लंबा वाक्य है। Hello world, this is a sentence. ".repeat(10)
}

// ---- RS-59: logs never carry request text ----

#[tokio::test]
async fn security_gateway_logs_infolevel_noRequestText() {
    let rig = Rig::new(8, false);
    let addr = rig.serve().await;
    let english = "Zqxjvkalpha wqpzmbeta";
    let hindi = "ज़ुक्वतोमार नमस्ते";
    let rest_marker = "Zqxjvkrestbody";

    // REST success, in both languages.
    for text in [english, hindi] {
        let res = rig
            .post(&json!({ "text": text, "voice": "hi-f-one", "format": "pcm" }))
            .await;
        assert_eq!(res.status(), StatusCode::OK);
        read_all(res).await;
    }
    // REST error paths that carry the text: unknown voice, bad pace, malformed JSON, a stream
    // that fails in the engine.
    let res = rig
        .post(&json!({ "text": rest_marker, "voice": "no-such-voice" }))
        .await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let res = rig
        .post(&json!({ "text": rest_marker, "voice": "hi-f-one", "pace": 9.0 }))
        .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let res = rig
        .post_raw(&format!(r#"{{"text":"{rest_marker}","voice":"#))
        .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let failing = format!("{rest_marker} {FAIL_WORD}");
    let res = rig
        .post(&json!({ "text": failing, "voice": "hi-f-one", "format": "pcm" }))
        .await;
    assert!(res.status().is_server_error(), "{}", res.status());

    // WebSocket success and error paths.
    let frames = ws_session(
        addr,
        &json!({ "type": "start", "voice": "hi-f-one", "format": "pcm" }),
        &[english, ". ", hindi],
    )
    .await;
    assert!(frames.iter().any(|f| f["type"] == "done"), "{frames:?}");
    let frames = ws_session(
        addr,
        &json!({ "type": "start", "voice": "no-such-voice" }),
        &[english],
    )
    .await;
    assert!(frames.iter().any(|f| f["type"] == "error"), "{frames:?}");
    let failing = format!("{english} {FAIL_WORD} .");
    ws_session(
        addr,
        &json!({ "type": "start", "voice": "hi-f-one", "format": "pcm" }),
        &[&failing],
    )
    .await;

    let events = telemetry::testing::captured();
    // The capture must be live, or the assertions below would pass on nothing.
    assert!(
        events.iter().any(|e| e.text.contains("request completed")),
        "no request log was captured"
    );
    // Every level is checked, so debug and trace lines cannot hold the text either.
    let markers = ["zqxjvk", "wqpzmbeta", "ज़ुक्वतोमार", "नमस्ते"];
    for event in &events {
        let lower = event.text.to_lowercase();
        for marker in markers {
            assert!(
                !lower.contains(marker),
                "request text leaked into a log line: {event:?}"
            );
        }
    }
}

#[tokio::test]
async fn integration_gateway_logs_debuglogtext_onlywhenenabled() {
    let marker = "Zqxjvkdebugon";
    let off = Rig::new(8, false);
    read_all(
        off.post(&json!({ "text": "Zqxjvkdebugoff", "voice": "hi-f-one", "format": "pcm" }))
            .await,
    )
    .await;
    let on = Rig::new(8, true);
    read_all(
        on.post(&json!({ "text": marker, "voice": "hi-f-one", "format": "pcm" }))
            .await,
    )
    .await;
    let events = telemetry::testing::captured();
    assert!(
        events
            .iter()
            .any(|e| e.level == tracing::Level::DEBUG && e.text.contains(marker)),
        "debug text logging produced nothing"
    );
    assert!(!events
        .iter()
        .any(|e| e.text.to_lowercase().contains("zqxjvkdebugoff")));
}

// ---- RS-60, RS-28: the scrape ----

#[tokio::test]
async fn integration_gateway_metrics_scrape_allnamedmetricspresent() {
    let rig = Rig::new(1, false);
    let addr = rig.serve().await;

    let ok = rig
        .post(&json!({ "text": "Hello there.", "voice": "hi-f-one", "format": "opus" }))
        .await;
    assert_eq!(ok.status(), StatusCode::OK);
    read_all(ok).await;
    let unknown = rig
        .post(&json!({ "text": "Hello.", "voice": "no-such-voice" }))
        .await;
    assert_eq!(unknown.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let frames = ws_session(
        addr,
        &json!({ "type": "start", "voice": "en-m-two", "format": "pcm" }),
        &["Hello again."],
    )
    .await;
    assert!(frames.iter().any(|f| f["type"] == "done"), "{frames:?}");

    // Hold the only slot with a stream nobody reads, then get rejected.
    let held = rig
        .post(&json!({ "text": long_text(), "voice": "hi-f-one", "format": "pcm" }))
        .await;
    assert_eq!(held.status(), StatusCode::OK);
    let rejected = rig
        .post(&json!({ "text": "Hello.", "voice": "hi-f-one" }))
        .await;
    assert_eq!(rejected.status(), StatusCode::SERVICE_UNAVAILABLE);

    let body = rig
        .scrape_until(|b| {
            value_of(b, "yuyin_chars_total", &[]).is_some_and(|v| v > 0.0)
                && series(b, "yuyin_ttfa_seconds_count").len() >= 2
        })
        .await;

    assert_eq!(value_of(&body, "yuyin_capacity_streams", &[]), Some(1.0));
    assert_eq!(value_of(&body, "yuyin_active_streams", &[]), Some(1.0));
    assert!(value_of(&body, "yuyin_worker_queue_depth", &[]).is_some());
    for (voice, format) in [("hi-f-one", "opus"), ("en-m-two", "pcm")] {
        let count = value_of(
            &body,
            "yuyin_ttfa_seconds_count",
            &[&format!("voice=\"{voice}\""), &format!("format=\"{format}\"")],
        );
        assert!(count.is_some_and(|c| c >= 1.0), "{voice} {format}\n{body}");
    }
    assert!(value_of(&body, "yuyin_ttfa_seconds_bucket", &["le=\"0.3\""]).is_some());
    assert!(value_of(&body, "yuyin_rtf_count", &[]).is_some_and(|c| c >= 1.0));
    assert!(value_of(&body, "yuyin_rtf_bucket", &["le=\"1\""]).is_some());
    for labels in [
        ["endpoint=\"speech\"", "status=\"200\"", "error_code=\"none\""],
        [
            "endpoint=\"speech\"",
            "status=\"422\"",
            "error_code=\"unknown_voice\"",
        ],
        [
            "endpoint=\"speech\"",
            "status=\"503\"",
            "error_code=\"at_capacity\"",
        ],
    ] {
        assert!(
            value_of(&body, "yuyin_requests_total", &labels).is_some_and(|c| c >= 1.0),
            "{labels:?}\n{body}"
        );
    }
    assert!(value_of(
        &body,
        "yuyin_requests_total",
        &["endpoint=\"speech_stream\"", "status=\"101\""]
    )
    .is_some_and(|c| c >= 1.0));
    assert_eq!(
        value_of(&body, "yuyin_rejected_total", &["reason=\"at_capacity\""]),
        Some(1.0)
    );
    assert_eq!(
        value_of(&body, "yuyin_rejected_total", &["reason=\"queue_full\""]),
        Some(0.0)
    );
    drop(held);
    rig.idle().await;
}

#[tokio::test]
async fn integration_gateway_metrics_labels_holdnotextorkeyorcustomer() {
    let rig = Rig::new(4, false);
    let text = "Zqxjvklabels sentence.";
    read_all(
        rig.post(&json!({ "text": text, "voice": "hi-f-one", "format": "pcm" }))
            .await,
    )
    .await;
    let body = rig
        .scrape_until(|b| !series(b, "yuyin_ttfa_seconds_count").is_empty())
        .await;
    let lower = body.to_lowercase();
    for forbidden in ["zqxjvk", "key-a", &token("a").to_lowercase()] {
        assert!(!lower.contains(forbidden), "{forbidden} in metrics");
    }
}

#[tokio::test]
async fn integration_gateway_metrics_notreachablefrompubliclistener() {
    let rig = Rig::new(4, false);
    let req = Request::builder()
        .uri("/metrics")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("a")))
        .body(Body::empty())
        .unwrap();
    let res = rig.app().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let body = String::from_utf8(read_all(res).await).unwrap();
    assert!(!body.contains("yuyin_"));
}

// ---- AD-11, AD-14, AD-16 ----

#[tokio::test]
async fn integration_admission_permit_released_on_stream_end_error_disconnect() {
    let rig = Rig::new(4, false);
    // Completed.
    read_all(
        rig.post(&json!({ "text": "Hello there.", "voice": "hi-f-one", "format": "pcm" }))
            .await,
    )
    .await;
    // Client disconnect: the body is dropped unread.
    let res = rig
        .post(&json!({ "text": long_text(), "voice": "hi-f-one", "format": "pcm" }))
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    drop(res);
    // Engine error.
    let res = rig
        .post(&json!({ "text": format!("hi {FAIL_WORD}"), "voice": "hi-f-one", "format": "pcm" }))
        .await;
    drop(res);
    let body = rig
        .scrape_until(|b| value_of(b, "yuyin_active_streams", &[]) == Some(0.0))
        .await;
    assert_eq!(value_of(&body, "yuyin_active_streams", &[]), Some(0.0));
    assert_eq!(rig.admission.snapshot().active, 0);
}

#[tokio::test]
async fn integration_admission_rejected_metric_incremented_by_reason() {
    let rig = Rig::new(1, false);
    let held = rig
        .post(&json!({ "text": long_text(), "voice": "hi-f-one", "format": "pcm" }))
        .await;
    for expected in [1.0, 2.0] {
        let res = rig
            .post(&json!({ "text": "Hello.", "voice": "hi-f-one" }))
            .await;
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = rig.scrape().await;
        assert_eq!(
            value_of(&body, "yuyin_rejected_total", &["reason=\"at_capacity\""]),
            Some(expected)
        );
    }
    drop(held);
    rig.idle().await;
}

#[tokio::test]
async fn integration_admission_utilisation_metric_ratio_for_hpa() {
    let rig = Rig::new(4, false);
    let first = rig
        .post(&json!({ "text": long_text(), "voice": "hi-f-one", "format": "pcm" }))
        .await;
    let second = rig
        .post(&json!({ "text": long_text(), "voice": "hi-f-one", "format": "pcm" }))
        .await;
    let body = rig.scrape().await;
    let active = value_of(&body, "yuyin_active_streams", &[]).unwrap();
    let capacity = value_of(&body, "yuyin_capacity_streams", &[]).unwrap();
    assert!((active / capacity - 0.5).abs() < f64::EPSILON, "{body}");
    drop((first, second));
    rig.idle().await;
}

// ---- RS-62, RS-63 ----

#[tokio::test]
async fn integration_gateway_traces_normalisequeuesynthesisencode_spans() {
    let rig = Rig::new(4, false);
    let res = rig
        .post(&json!({ "text": "Hello there, friend.", "voice": "hi-f-one", "format": "opus" }))
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    let request_id = res.headers()["x-request-id"].to_str().unwrap().to_owned();
    read_all(res).await;

    let mut names = Vec::new();
    for _ in 0..500 {
        names = spans_of_request(&request_id);
        let all = ["normalise", "queue_wait", "synthesise", "encode"];
        if all.iter().all(|n| names.iter().any(|m| m == n)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("spans of {request_id}: {names:?}");
}

/// Names of the spans in the trace of the request span whose `request_id` is `id`.
fn spans_of_request(id: &str) -> Vec<String> {
    let spans = telemetry::testing::finished_spans();
    let root = spans.iter().find(|s| {
        s.name == "request"
            && s.attributes
                .iter()
                .any(|kv| kv.key.as_str() == "request_id" && kv.value.as_str() == id)
    });
    let Some(root) = root else {
        return Vec::new();
    };
    spans
        .iter()
        .filter(|s| s.span_context.trace_id() == root.span_context.trace_id())
        .map(|s| s.name.to_string())
        .collect()
}

/// Log writer that keeps everything in memory.
#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl tracing_subscriber::fmt::MakeWriter<'_> for Buffer {
    type Writer = Buffer;
    fn make_writer(&self) -> Buffer {
        self.clone()
    }
}

#[tokio::test]
async fn integration_gateway_logs_json_carriesrequestid() {
    let rig = Rig::new(4, false);
    let buffer = Buffer::default();
    let subscriber =
        tracing_subscriber::registry().with(telemetry::fmt_layer(true, buffer.clone()));
    let _guard = tracing::subscriber::set_default(subscriber);
    let res = rig
        .post(&json!({ "text": "Hello there.", "voice": "hi-f-one", "format": "pcm" }))
        .await;
    let header_id = res.headers()["x-request-id"].to_str().unwrap().to_owned();
    read_all(res).await;
    let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let completed = lines
        .iter()
        .find(|l| l["fields"]["message"] == "request completed")
        .unwrap_or_else(|| panic!("no completion line in {text}"));
    assert_eq!(completed["span"]["request_id"], header_id.as_str());
    assert_eq!(completed["fields"]["status"], 200);
    assert!(!text.to_lowercase().contains("hello there"));
}
