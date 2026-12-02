//! Logs and traces (S3-T12). Skeleton: filled in by the implementation commit.

use tracing_subscriber::{fmt::MakeWriter, registry::LookupSpan, Layer};

/// The log layer: JSON when `json`, plain text otherwise.
pub fn fmt_layer<S, W>(_json: bool, writer: W) -> Box<dyn Layer<S> + Send + Sync + 'static>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::fmt::layer().with_writer(writer).boxed()
}

#[cfg(test)]
pub(crate) mod testing {
    use opentelemetry_sdk::trace::SpanData;

    /// One captured log event or span.
    #[derive(Debug, Clone)]
    pub struct Captured {
        pub level: tracing::Level,
        pub text: String,
    }

    pub fn install() {}

    pub fn captured() -> Vec<Captured> {
        Vec::new()
    }

    pub fn finished_spans() -> Vec<SpanData> {
        Vec::new()
    }
}
