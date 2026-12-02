//! Prometheus metrics (ARCHITECTURE section 14, S3-T12).
//!
//! Every metric name lives here and nowhere else (ADR-019). The registry belongs to
//! [`Metrics`], one per [`AppState`](crate::rest::AppState), so tests and the process never
//! share counters and nothing is global.
//!
//! | Series | Type | Labels | Source |
//! |---|---|---|---|
//! | `yuyin_active_streams` | gauge | none | `Admission::snapshot`, read at scrape |
//! | `yuyin_capacity_streams` | gauge | none | `Admission::snapshot`, read at scrape |
//! | `yuyin_worker_queue_depth` | gauge | none | worker pool queue, read at scrape |
//! | `yuyin_rejected_total` | counter | `reason` | `Admission::rejected`, read at scrape |
//! | `yuyin_ttfa_seconds` | histogram | `voice`, `format` | stream settlement |
//! | `yuyin_rtf` | histogram | none | pipeline observer, per segment |
//! | `yuyin_requests_total` | counter | `endpoint`, `status`, `error_code` | request middleware |
//! | `yuyin_chars_total` | counter | none | stream settlement (code points billed) |
//!
//! Label values are bounded: `voice` is a catalogue id (checked against the registry before
//! the stream starts), `format` is one of three, `reason` one of two, `endpoint` one of seven,
//! `status` an HTTP status and `error_code` one of the contracted codes or `none`. Request
//! text, API keys and customer ids are never labels.
//!
//! The admission series are pulled at scrape time instead of pushed on every change, so they
//! cannot drift from the controller. `/metrics` is served by [`router`] on the internal
//! `YUYIN_METRICS_BIND` listener only; the public router has no such route.
//!
//! Drain: `yuyin_drain_cut_streams_total` belongs to S3-T10. Add its name to the constants
//! below, describe it in [`Metrics::new`], and increment it with [`Metrics::counter`] where
//! the drain deadline cuts a stream. Nothing here counts it.

use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{MatchedPath, Request, State},
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use metrics::{Counter, Gauge, Histogram, Key, Label, Level, Metadata, Recorder, Unit};
use metrics_exporter_prometheus::{
    Matcher, PrometheusBuilder, PrometheusHandle, PrometheusRecorder,
};

use crate::admission::{Admission, RejectReason};
use crate::errors::ErrorCodeLabel;
use crate::rest::AppState;
use crate::speech::{StreamOutcome, StreamPermit};
use yuyin_gateway::pipeline::{PipelineObserver, SegmentTiming};

/// Streams holding a permit now.
pub const ACTIVE_STREAMS: &str = "yuyin_active_streams";
/// Configured capacity in streams.
pub const CAPACITY_STREAMS: &str = "yuyin_capacity_streams";
/// Time from admission to the first audio byte.
pub const TTFA_SECONDS: &str = "yuyin_ttfa_seconds";
/// Synthesis time divided by audio duration, per segment.
pub const RTF: &str = "yuyin_rtf";
/// Requests answered, by endpoint, status and error code.
pub const REQUESTS_TOTAL: &str = "yuyin_requests_total";
/// Code points billed.
pub const CHARS_TOTAL: &str = "yuyin_chars_total";
/// Requests turned away by admission, by reason.
pub const REJECTED_TOTAL: &str = "yuyin_rejected_total";
/// Jobs waiting for a synthesis worker.
pub const WORKER_QUEUE_DEPTH: &str = "yuyin_worker_queue_depth";

/// Bucket bounds of `yuyin_ttfa_seconds`, dense around the 300 ms budget.
const TTFA_BUCKETS: [f64; 13] = [
    0.025, 0.05, 0.1, 0.15, 0.2, 0.25, 0.3, 0.4, 0.5, 0.75, 1.0, 2.0, 5.0,
];

/// Bucket bounds of `yuyin_rtf`, dense below 1 where a CPU engine must stay.
const RTF_BUCKETS: [f64; 13] = [
    0.01, 0.02, 0.05, 0.1, 0.15, 0.2, 0.3, 0.5, 0.75, 1.0, 1.5, 2.0, 5.0,
];

/// Metric registry of one gateway. Cheap to clone.
#[derive(Clone)]
pub struct Metrics {
    inner: Arc<Inner>,
}

struct Inner {
    recorder: PrometheusRecorder,
    handle: PrometheusHandle,
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

fn metadata() -> Metadata<'static> {
    Metadata::new(module_path!(), Level::INFO, Some(module_path!()))
}

fn labelled(name: &'static str, labels: &[(&'static str, &str)]) -> Key {
    let labels = labels
        .iter()
        .map(|(k, v)| Label::new(*k, (*v).to_owned()))
        .collect::<Vec<_>>();
    Key::from_parts(name, labels)
}

impl Metrics {
    /// A registry with every series described and the histogram buckets set.
    #[must_use]
    pub fn new() -> Self {
        // The bucket lists are non-empty constants, so this cannot fail; the fallback keeps
        // the exporter's own defaults rather than panicking.
        let builder = PrometheusBuilder::new()
            .set_buckets_for_metric(Matcher::Full(TTFA_SECONDS.to_owned()), &TTFA_BUCKETS)
            .and_then(|b| b.set_buckets_for_metric(Matcher::Full(RTF.to_owned()), &RTF_BUCKETS))
            .unwrap_or_else(|_| PrometheusBuilder::new());
        let recorder = builder.build_recorder();
        let handle = recorder.handle();
        for (name, unit, help) in [
            (
                ACTIVE_STREAMS,
                Unit::Count,
                "Streams holding an admission permit now.",
            ),
            (
                CAPACITY_STREAMS,
                Unit::Count,
                "Configured stream capacity of this node.",
            ),
            (
                WORKER_QUEUE_DEPTH,
                Unit::Count,
                "Synthesis jobs waiting for a worker.",
            ),
        ] {
            recorder.describe_gauge(name.into(), Some(unit), help.into());
        }
        for (name, help) in [
            (
                REQUESTS_TOTAL,
                "Requests answered, by endpoint, status and error code.",
            ),
            (CHARS_TOTAL, "Code points billed."),
            (
                REJECTED_TOTAL,
                "Requests turned away by admission, by reason.",
            ),
        ] {
            recorder.describe_counter(name.into(), Some(Unit::Count), help.into());
        }
        recorder.describe_histogram(
            TTFA_SECONDS.into(),
            Some(Unit::Seconds),
            "Time from admission to the first audio byte.".into(),
        );
        recorder.describe_histogram(
            RTF.into(),
            None,
            "Synthesis time divided by audio duration, per segment.".into(),
        );
        Self {
            inner: Arc::new(Inner { recorder, handle }),
        }
    }

    /// A counter of this registry. For series without a helper, such as T10's drain counter.
    pub fn counter(&self, name: &'static str, labels: &[(&'static str, &str)]) -> Counter {
        self.inner
            .recorder
            .register_counter(&labelled(name, labels), &metadata())
    }

    fn gauge(&self, name: &'static str) -> Gauge {
        self.inner
            .recorder
            .register_gauge(&labelled(name, &[]), &metadata())
    }

    fn histogram(&self, name: &'static str, labels: &[(&'static str, &str)]) -> Histogram {
        self.inner
            .recorder
            .register_histogram(&labelled(name, labels), &metadata())
    }

    /// Counts one answered request. `error_code` is `none` for a success.
    pub fn record_request(&self, endpoint: &str, status: u16, error_code: &str) {
        self.counter(
            REQUESTS_TOTAL,
            &[
                ("endpoint", endpoint),
                ("status", &status.to_string()),
                ("error_code", error_code),
            ],
        )
        .increment(1);
    }

    /// Records the end of a stream: time to first audio and the code points billed.
    pub fn record_stream(&self, voice: &str, format: &str, outcome: &StreamOutcome) {
        if let Some(ttfa) = outcome.ttfa {
            self.histogram(TTFA_SECONDS, &[("voice", voice), ("format", format)])
                .record(ttfa.as_secs_f64());
        }
        let billed = u64::try_from(outcome.chars_billed).unwrap_or(u64::MAX);
        self.counter(CHARS_TOTAL, &[]).increment(billed);
    }

    /// Records the real-time factor of one segment. Empty audio has no factor.
    pub fn record_rtf(&self, synthesis: Duration, audio: Duration) {
        if !audio.is_zero() {
            self.histogram(RTF, &[])
                .record(synthesis.as_secs_f64() / audio.as_secs_f64());
        }
    }

    /// The text exposition. The admission gauges and rejection counters are read now; the
    /// queue depth is given by the caller (`None` when no engine is configured).
    #[must_use]
    pub fn render(&self, admission: Option<&Admission>, queue_depth: Option<usize>) -> String {
        if let Some(admission) = admission {
            let snapshot = admission.snapshot();
            self.gauge(ACTIVE_STREAMS).set(count(snapshot.active));
            self.gauge(CAPACITY_STREAMS).set(count(snapshot.capacity));
            for reason in RejectReason::ALL {
                self.counter(REJECTED_TOTAL, &[("reason", reason.label())])
                    .absolute(admission.rejected(reason));
            }
        }
        if let Some(depth) = queue_depth {
            self.gauge(WORKER_QUEUE_DEPTH).set(count(depth));
        }
        self.inner.handle.render()
    }
}

#[allow(clippy::cast_precision_loss)] // stream counts are far below 2^52
fn count(n: usize) -> f64 {
    n as f64
}

/// Feeds the real-time factor of every finished segment into [`Metrics`].
#[derive(Debug)]
pub struct RtfObserver(pub Metrics);

impl PipelineObserver for RtfObserver {
    fn segment_finished(&self, timing: &SegmentTiming) {
        self.0.record_rtf(timing.synthesis, timing.audio_duration);
    }
}

/// Wraps a policy's permit to record time to first audio and billed characters when the
/// stream settles, whatever the policy is.
pub struct MeteredPermit {
    pub(crate) inner: Box<dyn StreamPermit>,
    pub(crate) metrics: Metrics,
    pub(crate) voice: String,
    pub(crate) format: &'static str,
}

impl StreamPermit for MeteredPermit {
    fn settle(self: Box<Self>, outcome: &StreamOutcome) {
        let Self {
            inner,
            metrics,
            voice,
            format,
        } = *self;
        inner.settle(outcome);
        metrics.record_stream(&voice, format, outcome);
    }
}

/// The `endpoint` label of a matched route. Unknown routes share `other`.
#[must_use]
pub fn endpoint_label(matched_path: Option<&str>) -> &'static str {
    match matched_path {
        Some("/v1/speech") => "speech",
        Some("/v1/speech/stream") => "speech_stream",
        Some("/v1/normalize") => "normalize",
        Some(p) if p.starts_with("/v1/voices") => "voices",
        Some("/healthz") => "healthz",
        Some("/readyz") => "readyz",
        _ => "other",
    }
}

/// Counts every response in `yuyin_requests_total`. A WebSocket upgrade counts once, as 101;
/// errors reported inside the socket are counted by the connection (see `ws`).
pub async fn track_requests(
    State(metrics): State<Metrics>,
    request: Request,
    next: Next,
) -> Response {
    let endpoint = endpoint_label(
        request
            .extensions()
            .get::<MatchedPath>()
            .map(MatchedPath::as_str),
    );
    let response = next.run(request).await;
    let code = response
        .extensions()
        .get::<ErrorCodeLabel>()
        .map_or("none", |label| label.0);
    metrics.record_request(endpoint, response.status().as_u16(), code);
    response
}

async fn scrape(State(state): State<AppState>) -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        state.render_metrics(),
    )
        .into_response()
}

/// Router of the internal metrics listener (`YUYIN_METRICS_BIND`). Never merged into the
/// public router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/metrics", get(scrape))
        .with_state(state)
}
