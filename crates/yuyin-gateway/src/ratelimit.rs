//! Per-key sliding-window rate limiter (PRD FR-012, FR-019).
//!
//! In-memory and per process, which is exact for one replica. The shared limiter that spans
//! replicas arrives with the Redis counters (`rl:` keys, Sprint 4); the middleware below keeps
//! the same shape so only [`RateLimiter::check`] changes.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
    Extension,
};

use crate::auth::Principal;
use crate::errors::{ApiError, ErrorCode};

/// Calls per key per window for `POST /v1/normalize` (PRD FR-012: 60 per minute per key).
pub const NORMALIZE_LIMIT: usize = 60;

/// Calls per key per window for `POST /v1/speech` (PRD FR-019: default 20 requests per second).
pub const SPEECH_LIMIT: usize = 20;

/// Window of the speech limit (PRD FR-019: one second).
pub const SPEECH_WINDOW: Duration = Duration::from_secs(1);

/// Length of the rate limit window (PRD FR-012: one minute).
pub const WINDOW: Duration = Duration::from_secs(60);

/// Map size above which expired keys are swept on insert, so idle keys do not accumulate.
const SWEEP_THRESHOLD: usize = 1024;

/// Counts calls per key in a sliding window.
#[derive(Debug)]
pub struct RateLimiter {
    limit: usize,
    window: Duration,
    hits: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl RateLimiter {
    /// A limiter allowing `limit` calls per `window` for each key.
    #[must_use]
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit,
            window,
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// Records a call for `key` now.
    ///
    /// # Errors
    /// Returns the time until the oldest counted call leaves the window when the limit is hit.
    pub fn check(&self, key: &str) -> Result<(), Duration> {
        self.check_at(key, Instant::now())
    }

    fn check_at(&self, key: &str, now: Instant) -> Result<(), Duration> {
        let mut hits = self.hits.lock().unwrap_or_else(PoisonError::into_inner);
        if hits.len() >= SWEEP_THRESHOLD && !hits.contains_key(key) {
            hits.retain(|_, q| {
                q.back()
                    .is_some_and(|t| now.duration_since(*t) < self.window)
            });
        }
        let queue = hits.entry(key.to_owned()).or_default();
        while queue
            .front()
            .is_some_and(|t| now.duration_since(*t) >= self.window)
        {
            queue.pop_front();
        }
        if queue.len() >= self.limit {
            let wait = queue.front().map_or(self.window, |t| {
                self.window.saturating_sub(now.duration_since(*t))
            });
            return Err(wait);
        }
        queue.push_back(now);
        Ok(())
    }
}

/// Axum middleware: counts the call against the authenticated key and answers 429
/// `rate_limited` with `Retry-After` when the limit is hit. Must run after
/// `auth::require_auth`, which stores the [`Principal`].
pub async fn limit_per_key(
    State(limiter): State<Arc<RateLimiter>>,
    Extension(principal): Extension<Principal>,
    request: Request,
    next: Next,
) -> Response {
    match limiter.check(&principal.key_id) {
        Ok(()) => next.run(request).await,
        Err(wait) => {
            // Round up so a client that waits exactly this long is let through.
            let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
            ApiError::new(
                ErrorCode::RateLimited,
                "Rate limit exceeded. Retry after the delay.",
            )
            .with_retry_after(seconds.max(1))
            .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_gateway_ratelimit_slidingwindow_limitperkey() {
        let limiter = RateLimiter::new(NORMALIZE_LIMIT, WINDOW);
        let t0 = Instant::now();
        for i in 0..NORMALIZE_LIMIT {
            let at = t0 + Duration::from_millis(i as u64);
            assert!(limiter.check_at("a", at).is_ok(), "call {i}");
        }
        let at = t0 + Duration::from_secs(10);
        let wait = limiter.check_at("a", at).unwrap_err();
        assert_eq!(wait, Duration::from_secs(50));
        // Another key is independent.
        assert!(limiter.check_at("b", at).is_ok());
        // Rejected calls are not counted: the window frees up when the oldest call expires.
        assert!(limiter
            .check_at("a", t0 + Duration::from_millis(59_999))
            .is_err());
        assert!(limiter.check_at("a", t0 + WINDOW).is_ok());
    }

    #[test]
    fn unit_gateway_ratelimit_idlekeys_sweptwhenmapgrows() {
        let limiter = RateLimiter::new(1, WINDOW);
        let t0 = Instant::now();
        for i in 0..SWEEP_THRESHOLD {
            assert!(limiter.check_at(&format!("k{i}"), t0).is_ok());
        }
        assert!(limiter.check_at("fresh", t0 + WINDOW).is_ok());
        let size = limiter
            .hits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        assert_eq!(size, 1);
    }
}
