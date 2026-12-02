//! Logs and traces (ARCHITECTURE section 14, S3-T12).
//!
//! Logs are JSON in stage and prod and plain text in dev. Every event inside a request carries
//! the request span, so `span.request_id` and `span.key_id` appear on each line. Request text
//! is never a span field or an event field. The only place it
//! can appear is the `debug!` event behind `YUYIN_DEBUG_LOG_TEXT` (see `AppState`).
//!
//! Traces use the `tracing` spans of the request: `request` (root), `normalise`, `queue_wait`,
//! `synthesise` and `encode`. They leave the process only when `YUYIN_OTLP_ENDPOINT` is set
//! (OTLP over HTTP, batched). `encode` is one span per audio chunk, so a collector should
//! sample by rate (for example a probabilistic sampler) rather than keep every trace.

use std::time::Instant;

use axum::{extract::MatchedPath, extract::Request, middleware::Next, response::Response};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::{
    fmt::MakeWriter, layer::SubscriberExt, registry::LookupSpan, util::SubscriberInitExt,
    EnvFilter, Layer, Registry,
};

use crate::config::ServeConfig;
use crate::metrics::endpoint_label;

/// The log layer: JSON when `json`, plain text otherwise. The JSON form includes the current
/// span, which holds `request_id` and `key_id`.
pub fn fmt_layer<S, W>(json: bool, writer: W) -> Box<dyn Layer<S> + Send + Sync + 'static>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    if json {
        tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(true)
            .with_span_list(false)
            .with_writer(writer)
            .boxed()
    } else {
        tracing_subscriber::fmt::layer().with_writer(writer).boxed()
    }
}

/// Flushes buffered spans when dropped. Keep it alive until the server has stopped.
#[derive(Debug, Default)]
pub struct Guard {
    provider: Option<SdkTracerProvider>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(provider) = self.provider.take() {
            let _ = provider.shutdown();
        }
    }
}

/// Appends `/v1/traces` unless the endpoint already names a signal path.
fn traces_url(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if base.ends_with("/v1/traces") {
        base.to_owned()
    } else {
        format!("{base}/v1/traces")
    }
}

/// Builds the OTLP tracer provider. The blocking HTTP client must not be created on an async
/// runtime thread, so the build runs on its own thread.
fn build_provider(endpoint: &str) -> Option<SdkTracerProvider> {
    let url = traces_url(endpoint);
    let built = std::thread::spawn(move || {
        use opentelemetry_otlp::WithExportConfig;
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_endpoint(url)
            .build()
            .ok()?;
        Some(
            SdkTracerProvider::builder()
                .with_batch_exporter(exporter)
                .build(),
        )
    })
    .join();
    built.ok().flatten()
}

/// Installs the global subscriber: filtered by `RUST_LOG` (default `info`), JSON unless the
/// environment is `dev`, with OTLP export when configured. A second call is a no-op.
pub fn init(cfg: &ServeConfig) -> Guard {
    let filter = || EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    let mut layers: Vec<Box<dyn Layer<Registry> + Send + Sync + 'static>> = Vec::new();
    layers.push(
        fmt_layer(!cfg.is_dev(), std::io::stderr)
            .with_filter(filter())
            .boxed(),
    );
    let provider = cfg.otlp_endpoint.as_deref().and_then(build_provider);
    if let Some(provider) = &provider {
        let tracer = provider.tracer("yuyin-gateway");
        layers.push(
            tracing_opentelemetry::layer()
                .with_tracer(tracer)
                .with_filter(filter())
                .boxed(),
        );
    }
    let installed = tracing_subscriber::registry()
        .with(layers)
        .try_init()
        .is_ok();
    Guard {
        provider: if installed { provider } else { None },
    }
}

/// Opens the `request` span around every request and logs its completion. The span is the
/// root of the trace; handlers record `request_id` (and auth records `key_id`) when known.
pub async fn request_span(request: Request, next: Next) -> Response {
    use tracing::Instrument as _;
    let endpoint = endpoint_label(
        request
            .extensions()
            .get::<MatchedPath>()
            .map(MatchedPath::as_str),
    );
    let span = tracing::info_span!(
        "request",
        endpoint,
        request_id = tracing::field::Empty,
        key_id = tracing::field::Empty,
    );
    let started = Instant::now();
    let response = next.run(request).instrument(span.clone()).await;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    span.in_scope(|| {
        tracing::info!(
            status = response.status().as_u16(),
            latency_ms,
            "request completed"
        );
    });
    response
}

/// In-memory capture of events and spans for tests. No network is involved.
#[cfg(test)]
pub(crate) mod testing {
    use std::fmt::Write as _;
    use std::sync::{Mutex, OnceLock, PoisonError};

    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
    use tracing::field::{Field, Visit};
    use tracing_subscriber::{
        filter::Targets, layer::Context, layer::SubscriberExt, registry::LookupSpan,
        util::SubscriberInitExt, Layer,
    };

    use opentelemetry::trace::TracerProvider as _;

    /// One captured log event, or the fields of one span.
    #[derive(Debug, Clone)]
    pub struct Captured {
        pub level: tracing::Level,
        pub text: String,
    }

    static EVENTS: Mutex<Vec<Captured>> = Mutex::new(Vec::new());
    static EXPORTER: OnceLock<InMemorySpanExporter> = OnceLock::new();

    #[derive(Default)]
    struct Text(String);

    impl Visit for Text {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }

    struct Capture;

    fn push(level: tracing::Level, text: String) {
        EVENTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Captured { level, text });
    }

    impl<S> Layer<S> for Capture
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            let mut text = Text::default();
            event.record(&mut text);
            push(*event.metadata().level(), text.0);
        }

        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::span::Id,
            _ctx: Context<'_, S>,
        ) {
            let mut text = Text(format!("span {}", attrs.metadata().name()));
            attrs.record(&mut text);
            push(*attrs.metadata().level(), text.0);
        }

        fn on_record(
            &self,
            id: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            ctx: Context<'_, S>,
        ) {
            let mut text = Text(String::from("span record"));
            values.record(&mut text);
            let level = ctx
                .span(id)
                .map_or(tracing::Level::INFO, |s| *s.metadata().level());
            push(level, text.0);
        }
    }

    /// Installs the capture as the process-wide subscriber. Idempotent.
    pub fn install() {
        EXPORTER.get_or_init(|| {
            let exporter = InMemorySpanExporter::default();
            let provider = SdkTracerProvider::builder()
                .with_simple_exporter(exporter.clone())
                .build();
            let tracer = provider.tracer("yuyin-gateway-test");
            // The provider lives for the process, like the subscriber.
            std::mem::forget(provider);
            let targets = Targets::new()
                .with_default(tracing::Level::INFO)
                .with_target("yuyin_gateway", tracing::Level::TRACE);
            let _ = tracing_subscriber::registry()
                .with(Capture.with_filter(targets.clone()))
                .with(super::fmt_layer(true, JsonSink).with_filter(targets))
                .with(tracing_opentelemetry::layer().with_tracer(tracer))
                .try_init();
            exporter
        });
    }

    static JSON: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    /// Writer of the JSON log layer: appends to [`JSON`].
    #[derive(Clone, Copy)]
    struct JsonSink;

    impl std::io::Write for JsonSink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            JSON.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl tracing_subscriber::fmt::MakeWriter<'_> for JsonSink {
        type Writer = JsonSink;
        fn make_writer(&self) -> JsonSink {
            *self
        }
    }

    /// The JSON log lines written so far, as the production JSON layer formats them.
    pub fn json_output() -> String {
        String::from_utf8_lossy(&JSON.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
    }

    /// Everything captured so far, events and span fields, at every level.
    pub fn captured() -> Vec<Captured> {
        EVENTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Spans that have ended.
    pub fn finished_spans() -> Vec<SpanData> {
        EXPORTER
            .get()
            .and_then(|e| e.get_finished_spans().ok())
            .unwrap_or_default()
    }
}
