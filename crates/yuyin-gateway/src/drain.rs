//! Graceful draining (ARCHITECTURE section 8, PRD NFR-004).
//!
//! On SIGTERM the node flips readiness to 503, stops admitting (REST and WebSocket, before any
//! audio), and waits up to `YUYIN_DRAIN_TIMEOUT_SECS` for the active streams. The listener stays
//! open for the whole drain so a probe or a load balancer can see the 503 and a late client gets
//! a clean refusal instead of a connection error. Streams still active at the deadline are cut,
//! settled for the segments already delivered, and counted in `yuyin_drain_cut_streams_total`
//! ([`Drain::cut_streams`]; the metrics endpoint is S3-T12).
//!
//! [`Drain`] is a cheap handle that clones share. The admission controller owns the original, so
//! the flag that stops admission and the flag `/readyz` reads are the same one.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

/// Drain timeout when `YUYIN_DRAIN_TIMEOUT_SECS` is unset outside dev (ARCHITECTURE section 18,
/// PRD NFR-004).
pub const DEFAULT_DRAIN_TIMEOUT_SECS: u64 = 120;

/// Drain timeout when `YUYIN_DRAIN_TIMEOUT_SECS` is unset in dev (ARCHITECTURE section 18).
pub const DEV_DRAIN_TIMEOUT_SECS: u64 = 5;

/// How often the wait looks at the active stream count.
pub const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// How long cut streams get to settle before the process stops waiting for them.
pub const CUT_SETTLE_WAIT: Duration = Duration::from_secs(5);

/// How a drain ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainOutcome {
    /// Every stream finished by itself.
    Completed,
    /// The deadline passed; this many streams were cut.
    Cut {
        /// Streams still active at the deadline.
        streams: usize,
    },
}

struct Inner {
    draining: AtomicBool,
    cut_streams: AtomicU64,
    cut: watch::Sender<bool>,
}

/// Shared drain state: the draining flag, the cut signal and the cut counter.
#[derive(Clone)]
pub struct Drain {
    inner: Arc<Inner>,
}

impl Default for Drain {
    fn default() -> Self {
        Self::new()
    }
}

impl Drain {
    /// A node that is not draining.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                draining: AtomicBool::new(false),
                cut_streams: AtomicU64::new(0),
                cut: watch::channel(false).0,
            }),
        }
    }

    /// Whether the node has started draining. `/readyz` answers 503 once true.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.inner.draining.load(Ordering::SeqCst)
    }

    /// Streams cut at a drain deadline since start. Read by metrics (S3-T12) as
    /// `yuyin_drain_cut_streams_total`.
    #[must_use]
    #[allow(dead_code)] // read by metrics (S3-T12)
    pub fn cut_streams(&self) -> u64 {
        self.inner.cut_streams.load(Ordering::Relaxed)
    }

    /// Resolves once streams must end because the drain deadline passed.
    pub async fn cut_requested(&self) {
        let mut cut = self.inner.cut.subscribe();
        // The sender lives in `inner`, which `self` keeps alive, so this only ends on a cut.
        let _ = cut.wait_for(|cut| *cut).await;
    }

    /// Starts draining. Returns false when it had already started.
    fn start(&self) -> bool {
        !self.inner.draining.swap(true, Ordering::SeqCst)
    }

    fn cut(&self, streams: usize) {
        let streams = u64::try_from(streams).unwrap_or(u64::MAX);
        self.inner.cut_streams.fetch_add(streams, Ordering::Relaxed);
        self.inner.cut.send_replace(true);
    }

    /// Drains: flips to draining, then waits until `active` reports no streams or `timeout`
    /// passes. At the deadline the remaining streams are counted, told to end, and given
    /// [`CUT_SETTLE_WAIT`] to settle.
    ///
    /// `active` is the count of streams holding an admission slot (`Admission::snapshot`).
    pub async fn drain(&self, active: impl Fn() -> usize, timeout: Duration) -> DrainOutcome {
        self.start();
        let deadline = Instant::now() + timeout;
        loop {
            if active() == 0 {
                return DrainOutcome::Completed;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            tokio::time::sleep(POLL_INTERVAL.min(deadline - now)).await;
        }
        let streams = active();
        if streams == 0 {
            return DrainOutcome::Completed;
        }
        tracing::warn!(
            streams,
            timeout_secs = timeout.as_secs(),
            "drain timeout reached, cutting streams still active"
        );
        self.cut(streams);
        let settle_deadline = Instant::now() + CUT_SETTLE_WAIT;
        while active() > 0 && Instant::now() < settle_deadline {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        DrainOutcome::Cut { streams }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    fn counter(n: usize) -> Arc<AtomicUsize> {
        Arc::new(AtomicUsize::new(n))
    }

    fn reader(n: &Arc<AtomicUsize>) -> impl Fn() -> usize {
        let n = Arc::clone(n);
        move || n.load(Ordering::SeqCst)
    }

    #[test]
    fn unit_gateway_drain_new_notdraining_zerocut() {
        let drain = Drain::new();
        assert!(!drain.is_draining());
        assert_eq!(drain.cut_streams(), 0);
        assert!(drain.start());
        assert!(!drain.start(), "a second start reports it was started");
        assert!(drain.clone().is_draining(), "clones share the flag");
    }

    // DR-19: idle node returns at once, with no cut.
    #[tokio::test(start_paused = true)]
    async fn unit_gateway_drain_wait_exitsatonce_whenidle_cutsatdeadline() {
        let drain = Drain::new();
        let started = Instant::now();
        let outcome = drain.drain(|| 0, Duration::from_secs(120)).await;
        assert_eq!(outcome, DrainOutcome::Completed);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(drain.is_draining());
        assert_eq!(drain.cut_streams(), 0);
    }

    // DR-04 on a scaled clock: it waits for streams and leaves as soon as they end.
    #[tokio::test(start_paused = true)]
    async fn unit_gateway_drain_wait_streamsend_returnsbeforedeadline() {
        let drain = Drain::new();
        let active = counter(3);
        let finishing = Arc::clone(&active);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(40)).await;
            finishing.store(0, Ordering::SeqCst);
        });
        let started = Instant::now();
        let outcome = drain.drain(reader(&active), Duration::from_secs(120)).await;
        assert_eq!(outcome, DrainOutcome::Completed);
        let waited = started.elapsed();
        assert!(waited >= Duration::from_secs(40), "{waited:?}");
        assert!(waited < Duration::from_secs(41), "{waited:?}");
        assert_eq!(drain.cut_streams(), 0);
    }

    // DR-06 and DR-18: streams outlasting the deadline are counted and told to end.
    #[tokio::test(start_paused = true)]
    async fn unit_gateway_drain_wait_outlastsdeadline_cutsonceandcounts() {
        let drain = Drain::new();
        let active = counter(2);
        let watcher = drain.clone();
        let settle = Arc::clone(&active);
        tokio::spawn(async move {
            watcher.cut_requested().await;
            settle.store(0, Ordering::SeqCst);
        });
        let outcome = drain.drain(reader(&active), Duration::from_secs(120)).await;
        assert_eq!(outcome, DrainOutcome::Cut { streams: 2 });
        assert_eq!(drain.cut_streams(), 2);
        // Late subscribers see the cut at once.
        drain.cut_requested().await;
    }

    #[tokio::test(start_paused = true)]
    async fn unit_gateway_drain_wait_cutstreamsnotsettling_stopsafterwait() {
        let drain = Drain::new();
        let started = Instant::now();
        let outcome = drain.drain(|| 1, Duration::from_secs(10)).await;
        assert_eq!(outcome, DrainOutcome::Cut { streams: 1 });
        assert!(started.elapsed() <= Duration::from_secs(10) + CUT_SETTLE_WAIT + POLL_INTERVAL);
    }
}
