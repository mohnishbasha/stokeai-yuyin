//! `GET /v1/speech/stream` (ARCHITECTURE sections 4.2 and 11.8). Stub: the endpoint answers
//! 501 until the implementation lands in the next commit.

use std::time::Duration;

use axum::{http::StatusCode, response::IntoResponse, response::Response};

/// Route path of the endpoint.
pub const PATH: &str = "/v1/speech/stream";

/// Limits and timeouts of one connection.
#[derive(Debug, Clone, Copy)]
pub struct WsLimits {
    /// Code points per connection.
    pub max_chars: usize,
    /// Longest connection.
    pub max_duration: Duration,
    /// No client frames for this long closes the connection.
    pub idle_timeout: Duration,
    /// Server ping interval.
    pub ping_interval: Duration,
    /// A write stalled this long closes the connection.
    pub stall_timeout: Duration,
}

impl Default for WsLimits {
    fn default() -> Self {
        Self {
            max_chars: 20_000,
            max_duration: Duration::from_secs(600),
            idle_timeout: Duration::from_secs(30),
            ping_interval: Duration::from_secs(20),
            stall_timeout: Duration::from_secs(30),
        }
    }
}

/// Holds incoming text until a clause boundary.
#[derive(Debug, Default)]
pub struct TextBuffer;

impl TextBuffer {
    /// Appends text.
    pub fn push(&mut self, _text: &str) {}
    /// Text ready to synthesise.
    pub fn take_ready(&mut self) -> Option<String> {
        None
    }
    /// Everything buffered.
    pub fn take_all(&mut self) -> Option<String> {
        None
    }
    /// Held code points.
    pub fn len(&self) -> usize {
        0
    }
}

/// Upgrade handler.
pub async fn upgrade() -> Response {
    StatusCode::NOT_IMPLEMENTED.into_response()
}

#[cfg(test)]
mod tests;
