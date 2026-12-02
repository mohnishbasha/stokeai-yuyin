//! Prometheus metrics (S3-T12). Skeleton: filled in by the implementation commit.

use axum::{routing::get, Router};

use crate::admission::Admission;
use crate::rest::AppState;

/// Metric registry of one gateway.
#[derive(Debug, Clone, Default)]
pub struct Metrics;

impl Metrics {
    /// A registry with every series described.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// The text exposition.
    #[must_use]
    pub fn render(&self, _admission: Option<&Admission>, _queue_depth: Option<usize>) -> String {
        String::new()
    }
}

/// Router of the internal metrics listener.
pub fn router(state: AppState) -> Router {
    Router::new().route(
        "/metrics",
        get(move || {
            let body = state.render_metrics();
            async move { body }
        }),
    )
}
