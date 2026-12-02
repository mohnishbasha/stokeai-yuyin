//! Shared error envelope (ARCHITECTURE section 12, "Error model").
//!
//! Every REST error is `{ "error": { "code", "message", "request_id" } }`, with `retry_after`
//! (seconds) added for `rate_limited` and `at_capacity`, which also set the `Retry-After`
//! header. Messages never echo request text. Only the codes listed in the architecture exist
//! here; handlers pick one of [`ErrorCode`] and never invent a string.

// Later Sprint 3 tasks (speech, admission, drain) use the codes that no handler needs yet.
#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::json;

/// Machine-readable error codes with their HTTP status (ARCHITECTURE section 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// 400: malformed JSON, missing field, value out of range, bad enum.
    InvalidRequest,
    /// 401: missing, malformed, unknown, or revoked key.
    InvalidApiKey,
    /// 402: balance and grant cannot cover the reservation.
    InsufficientCredits,
    /// 403: key scope, voice allowlist, or monthly character cap forbids the call.
    KeyRestricted,
    /// 403: organization status is `suspended`.
    OrgSuspended,
    /// 413: text exceeds the limit (5,000 code points REST, 20,000 WebSocket, 64 KiB body).
    TextTooLong,
    /// 422: voice id not in the registry or not visible to the caller.
    UnknownVoice,
    /// 422: language value not supported for the voice or request.
    UnsupportedLanguage,
    /// 429: per-key, per-organization, or ingress limit exceeded.
    RateLimited,
    /// 503: admission semaphore is full or the node is draining.
    AtCapacity,
    /// 503: engine not warmed, model failed verification, or workers unavailable.
    EngineUnavailable,
}

impl ErrorCode {
    /// The wire string clients switch on.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidApiKey => "invalid_api_key",
            Self::InsufficientCredits => "insufficient_credits",
            Self::KeyRestricted => "key_restricted",
            Self::OrgSuspended => "org_suspended",
            Self::TextTooLong => "text_too_long",
            Self::UnknownVoice => "unknown_voice",
            Self::UnsupportedLanguage => "unsupported_language",
            Self::RateLimited => "rate_limited",
            Self::AtCapacity => "at_capacity",
            Self::EngineUnavailable => "engine_unavailable",
        }
    }

    /// The HTTP status for the code.
    #[must_use]
    pub const fn status(self) -> StatusCode {
        match self {
            Self::InvalidRequest => StatusCode::BAD_REQUEST,
            Self::InvalidApiKey => StatusCode::UNAUTHORIZED,
            Self::InsufficientCredits => StatusCode::PAYMENT_REQUIRED,
            Self::KeyRestricted | Self::OrgSuspended => StatusCode::FORBIDDEN,
            Self::TextTooLong => StatusCode::PAYLOAD_TOO_LARGE,
            Self::UnknownVoice | Self::UnsupportedLanguage => StatusCode::UNPROCESSABLE_ENTITY,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::AtCapacity | Self::EngineUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

/// An error ready to be rendered as the contract envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    code: ErrorCode,
    message: String,
    request_id: String,
    retry_after: Option<u64>,
}

impl ApiError {
    /// Builds an error with a fresh request id. `message` is English, for developers, and must
    /// not contain request text.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            request_id: new_request_id(),
            retry_after: None,
        }
    }

    /// Uses the caller's request id instead of a generated one.
    #[must_use]
    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = request_id.into();
        self
    }

    /// Sets `retry_after` in the body and the `Retry-After` header, in seconds.
    #[must_use]
    pub fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    /// The error code.
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        self.code
    }

    /// The developer message (never request text).
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Seconds to wait before retrying, for `rate_limited` and `at_capacity`.
    #[must_use]
    pub fn retry_after(&self) -> Option<u64> {
        self.retry_after
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut error = json!({
            "code": self.code.as_str(),
            "message": self.message,
            "request_id": self.request_id,
        });
        if let (Some(seconds), Some(map)) = (self.retry_after, error.as_object_mut()) {
            map.insert("retry_after".to_owned(), json!(seconds));
        }
        let mut response = (
            self.code.status(),
            [(header::CONTENT_TYPE, "application/json")],
            json!({ "error": error }).to_string(),
        )
            .into_response();
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        // Read by the request metrics (`yuyin_requests_total{error_code}`).
        response
            .extensions_mut()
            .insert(ErrorCodeLabel(self.code.as_str()));
        response
    }
}

/// Response extension naming the error code of an error response, for metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorCodeLabel(pub &'static str);

/// Generates a request id: `req_` plus the start-up time and a process counter in hex. Unique
/// within a process and across restarts; S3-T07 may replace it when it adds request tracing.
#[must_use]
pub fn new_request_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("req_{nanos:x}{n:04x}")
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;

    use super::*;

    const ALL: [(ErrorCode, &str, u16); 11] = [
        (ErrorCode::InvalidRequest, "invalid_request", 400),
        (ErrorCode::InvalidApiKey, "invalid_api_key", 401),
        (ErrorCode::InsufficientCredits, "insufficient_credits", 402),
        (ErrorCode::KeyRestricted, "key_restricted", 403),
        (ErrorCode::OrgSuspended, "org_suspended", 403),
        (ErrorCode::TextTooLong, "text_too_long", 413),
        (ErrorCode::UnknownVoice, "unknown_voice", 422),
        (ErrorCode::UnsupportedLanguage, "unsupported_language", 422),
        (ErrorCode::RateLimited, "rate_limited", 429),
        (ErrorCode::AtCapacity, "at_capacity", 503),
        (ErrorCode::EngineUnavailable, "engine_unavailable", 503),
    ];

    async fn render(err: ApiError) -> (Response, serde_json::Value) {
        let mut res = err.into_response();
        let body = std::mem::take(res.body_mut()).collect().await.unwrap();
        let value = serde_json::from_slice(&body.to_bytes()).unwrap();
        (res, value)
    }

    #[test]
    fn unit_gateway_errors_codes_statusandretryable_matcharchitecture() {
        for (code, wire, status) in ALL {
            assert_eq!(code.as_str(), wire);
            assert_eq!(code.status().as_u16(), status, "{wire}");
        }
    }

    #[tokio::test]
    async fn unit_gateway_errors_envelope_shape_requestidpresent() {
        let (res, body) = render(ApiError::new(ErrorCode::UnknownVoice, "No such voice.")).await;
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "application/json");
        assert!(res.headers().get(header::RETRY_AFTER).is_none());
        let error = &body["error"];
        assert_eq!(error["code"], "unknown_voice");
        assert_eq!(error["message"], "No such voice.");
        assert!(error["request_id"].as_str().unwrap().starts_with("req_"));
        assert!(error.get("retry_after").is_none());
    }

    #[tokio::test]
    async fn unit_gateway_errors_retryafter_headerandbody_andcustomrequestid() {
        let err = ApiError::new(ErrorCode::RateLimited, "Slow down.")
            .with_retry_after(7)
            .with_request_id("abc");
        assert_eq!(err.code(), ErrorCode::RateLimited);
        let (res, body) = render(err).await;
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(res.headers()[header::RETRY_AFTER], "7");
        assert_eq!(body["error"]["retry_after"], 7);
        assert_eq!(body["error"]["request_id"], "abc");
    }

    #[test]
    fn unit_gateway_errors_request_ids_are_unique() {
        assert_ne!(new_request_id(), new_request_id());
    }
}
