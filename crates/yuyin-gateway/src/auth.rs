//! API key authentication (ARCHITECTURE "Authentication", ADR-005).
//!
//! Requests carry `Authorization: Bearer <key>`. A [`KeyVerifier`] decides whether the key is
//! acceptable. Sprint 4 (S4-T04) adds the real verifier (hashed keys, cache); until then the only
//! verifier is the static dev key shim (S3-T14), which exists only when the crate is built with
//! the `dev-key` cargo feature and is accepted only when `YUYIN_ENV=dev`. Release builds
//! (Dockerfile.gateway, release workflow) do not enable the feature, so the shim is compiled out.

// The REST pipeline (S3-T03 onward) wires these in; until then only tests use them.
#![allow(dead_code)]

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{header, HeaderMap},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::errors::{ApiError, ErrorCode};

/// Message returned with `invalid_api_key` (one code for missing, malformed, unknown and revoked
/// keys, so responses never reveal why). Deliberately generic (PRD FR-035 AC-3).
const INVALID_API_KEY_MESSAGE: &str = "Missing or invalid API key.";

/// Name of the environment variable holding the deployment environment.
pub const ENV_VAR_ENVIRONMENT: &str = "YUYIN_ENV";

/// Name of the environment variable holding the static dev key.
pub const ENV_VAR_DEV_API_KEY: &str = "YUYIN_DEV_API_KEY";

/// The `YUYIN_ENV` value that enables the dev key.
#[cfg(feature = "dev-key")]
const ENVIRONMENT_DEV: &str = "dev";

/// Identity established by a verified key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    /// Stable identifier of the key (never the secret). Rate limits are counted per this id.
    pub key_id: String,
    /// True for `yy_test_` style keys, which select test mode (billing isolation).
    pub test_mode: bool,
}

/// Why authentication failed. Every variant maps to HTTP 401 `invalid_api_key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    /// No `Authorization` header, or it is not `Bearer <token>`.
    MissingOrMalformed,
    /// The key was presented but is not valid.
    InvalidKey,
}

/// Decides whether a presented API key is valid. The Sprint 4 hashed-key verifier implements this.
pub trait KeyVerifier: Send + Sync + 'static {
    /// Verifies `presented` (the token after `Bearer `).
    ///
    /// # Errors
    /// Returns [`AuthError::InvalidKey`] when the key is not accepted.
    fn verify(&self, presented: &str) -> Result<Principal, AuthError>;
}

/// Verifier that accepts nothing. The default when no verifier is configured, so a build or
/// environment without the dev key fails closed.
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyAll;

impl KeyVerifier for DenyAll {
    fn verify(&self, _presented: &str) -> Result<Principal, AuthError> {
        Err(AuthError::InvalidKey)
    }
}

/// Compares two byte strings without branching on where they first differ.
/// Length is not secret for this shim, so unequal lengths return early.
#[cfg(any(feature = "dev-key", test))]
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Key id of the dev key.
#[cfg(feature = "dev-key")]
const DEV_KEY_ID: &str = "dev";

/// Static dev key verifier. Present only with the `dev-key` feature.
#[cfg(feature = "dev-key")]
#[derive(Debug, Clone)]
pub struct DevKeyVerifier {
    key: String,
}

#[cfg(feature = "dev-key")]
impl KeyVerifier for DevKeyVerifier {
    fn verify(&self, presented: &str) -> Result<Principal, AuthError> {
        if constant_time_eq(self.key.as_bytes(), presented.as_bytes()) {
            Ok(Principal {
                key_id: DEV_KEY_ID.to_owned(),
                test_mode: true,
            })
        } else {
            Err(AuthError::InvalidKey)
        }
    }
}

/// Builds the dev key verifier when `environment` is `dev` and `key` is non-empty.
/// Returns `None` otherwise (fails closed).
#[cfg(feature = "dev-key")]
#[must_use]
pub fn dev_verifier(environment: Option<&str>, key: Option<&str>) -> Option<Arc<dyn KeyVerifier>> {
    if environment != Some(ENVIRONMENT_DEV) {
        return None;
    }
    let key = key.filter(|k| !k.is_empty())?;
    Some(Arc::new(DevKeyVerifier {
        key: key.to_owned(),
    }))
}

/// Release build: the dev key path does not exist, so no verifier is ever built.
#[cfg(not(feature = "dev-key"))]
#[must_use]
pub fn dev_verifier(
    _environment: Option<&str>,
    _key: Option<&str>,
) -> Option<Arc<dyn KeyVerifier>> {
    None
}

/// Reads `YUYIN_ENV` and `YUYIN_DEV_API_KEY` and returns the dev verifier if one applies.
#[must_use]
pub fn dev_verifier_from_env() -> Option<Arc<dyn KeyVerifier>> {
    let environment = std::env::var(ENV_VAR_ENVIRONMENT).ok();
    let key = std::env::var(ENV_VAR_DEV_API_KEY).ok();
    dev_verifier(environment.as_deref(), key.as_deref())
}

/// Extracts the token from `Authorization: Bearer <token>`.
fn bearer_token(headers: &HeaderMap) -> Result<&str, AuthError> {
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(AuthError::MissingOrMalformed)?;
    let (scheme, token) = value.split_once(' ').ok_or(AuthError::MissingOrMalformed)?;
    if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
        Ok(token)
    } else {
        Err(AuthError::MissingOrMalformed)
    }
}

/// Authenticates a request from its headers.
///
/// # Errors
/// Returns an [`AuthError`] when the header is absent, malformed, or the key is rejected.
pub fn authenticate(
    headers: &HeaderMap,
    verifier: &dyn KeyVerifier,
) -> Result<Principal, AuthError> {
    verifier.verify(bearer_token(headers)?)
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        ApiError::new(ErrorCode::InvalidApiKey, INVALID_API_KEY_MESSAGE).into_response()
    }
}

/// Axum middleware: rejects the request with 401 unless the bearer key verifies. On success the
/// [`Principal`] is stored in request extensions. Wire it with
/// `axum::middleware::from_fn_with_state(verifier, auth::require_auth)` on routes that need auth
/// (never on `/healthz`, `/readyz`).
pub async fn require_auth(
    State(verifier): State<Arc<dyn KeyVerifier>>,
    mut request: Request,
    next: Next,
) -> Response {
    match authenticate(request.headers(), verifier.as_ref()) {
        Ok(principal) => {
            tracing::Span::current().record("key_id", principal.key_id.as_str());
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(err) => err.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        middleware,
        routing::get,
        Router,
    };
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    /// Builds a fake key at run time so secret scanners never see a key-shaped literal.
    fn fake_key(tail: &str) -> String {
        ["yy", "test", "fixture", tail].join("_")
    }

    fn app(verifier: Arc<dyn KeyVerifier>) -> Router {
        Router::new()
            .route("/guarded", get(|| async { "ok" }))
            .layer(middleware::from_fn_with_state(verifier, require_auth))
    }

    async fn call(app: Router, auth: Option<&str>) -> (StatusCode, String) {
        let mut req = Request::get("/guarded");
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn test_auth_deny_all_valid_looking_key_returns_401_invalid_api_key() {
        let key = fake_key("a");
        let (status, body) = call(app(Arc::new(DenyAll)), Some(&format!("Bearer {key}"))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.contains(r#""code":"invalid_api_key""#), "{body}");
    }

    #[tokio::test]
    async fn test_auth_missing_or_malformed_header_returns_401_same_body() {
        let key = fake_key("a");
        let (s1, b1) = call(app(Arc::new(DenyAll)), None).await;
        let (s2, b2) = call(app(Arc::new(DenyAll)), Some(&key)).await;
        let (s3, b3) = call(app(Arc::new(DenyAll)), Some("Bearer ")).await;
        let (s4, b4) = call(app(Arc::new(DenyAll)), Some(&format!("Bearer {key}"))).await;
        for s in [s1, s2, s3, s4] {
            assert_eq!(s, StatusCode::UNAUTHORIZED);
        }
        // Bodies are identical apart from the per-request id.
        let strip = |body: &str| {
            let mut v: serde_json::Value = serde_json::from_str(body).unwrap();
            assert!(v["error"]["request_id"].is_string());
            v["error"]["request_id"] = serde_json::Value::Null;
            v
        };
        let first = strip(&b1);
        assert!([b2, b3, b4].iter().all(|b| strip(b) == first));
    }

    #[test]
    fn test_auth_constant_time_eq_compares_content_and_length() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn test_auth_error_variants_are_distinct() {
        assert_ne!(AuthError::MissingOrMalformed, AuthError::InvalidKey);
    }

    /// AK-17 companion: a build without the `dev-key` feature never yields a dev verifier, even
    /// with `YUYIN_ENV=dev` and a key set. Runs in the default `cargo test --workspace`.
    #[cfg(not(feature = "dev-key"))]
    #[tokio::test]
    async fn security_gateway_devkey_releasebuild_rejected() {
        let key = fake_key("rel");
        assert!(dev_verifier(Some("dev"), Some(&key)).is_none());
        let verifier = dev_verifier_from_env().unwrap_or_else(|| Arc::new(DenyAll));
        let (status, body) = call(app(verifier), Some(&format!("Bearer {key}"))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.contains("invalid_api_key"), "{body}");
    }

    #[cfg(feature = "dev-key")]
    mod dev_key {
        use super::*;

        #[tokio::test]
        async fn unit_gateway_devkey_envdev_accepted() {
            let key = fake_key("ok");
            let verifier = dev_verifier(Some("dev"), Some(&key)).unwrap();
            let (status, body) = call(app(verifier.clone()), Some(&format!("Bearer {key}"))).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let wrong = format!("Bearer {}", fake_key("no"));
            let (status, body) = call(app(verifier), Some(&wrong)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(body.contains("invalid_api_key"), "{body}");
        }

        #[test]
        fn unit_gateway_devkey_envnotdev_rejected() {
            let key = fake_key("env");
            for env in [None, Some(""), Some("prod"), Some("staging"), Some("DEV")] {
                assert!(dev_verifier(env, Some(&key)).is_none(), "{env:?}");
            }
        }

        #[test]
        fn test_auth_devkey_empty_key_never_accepted() {
            assert!(dev_verifier(Some("dev"), Some("")).is_none());
            assert!(dev_verifier(Some("dev"), None).is_none());
        }

        #[test]
        fn test_auth_devkey_principal_is_test_mode() {
            let key = fake_key("tm");
            let v = dev_verifier(Some("dev"), Some(&key)).unwrap();
            let principal = v.verify(&key).unwrap();
            assert!(principal.test_mode);
            assert_eq!(principal.key_id, "dev");
        }
    }
}
