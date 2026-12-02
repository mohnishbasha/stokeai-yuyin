//! Admission control (ARCHITECTURE section 8, PRD FR-019 and NFR-004).
//!
//! [`Admission`] is the [`SpeechPolicy`] that guards a node: a semaphore sized to
//! `capacity_streams`, acquired without waiting. A full node answers 503 `at_capacity` with
//! `Retry-After` before any audio exists, and never touches streams already admitted.
//!
//! The permit is an owned value. It is released by `Drop`, so it is released exactly once on
//! every path: normal end, error, client disconnect, a dropped handler future, an aborted
//! task and a panic that unwinds. [`StreamPermit::settle`] only consumes it.
//!
//! Drain (S3-T10) and metrics (S3-T12) read [`Admission::snapshot`] and
//! [`Admission::rejected`]; this module neither drains nor exports metrics.
//!
//! `capacity_streams` comes from `config/capacity.toml` (written by the benchmark harness, never
//! by hand) keyed by instance class, and `YUYIN_CAPACITY_STREAMS` overrides it
//! ([`resolve_capacity`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use crate::config::ServeConfig;
use crate::drain::Drain;
use crate::speech::{
    at_capacity, draining, PolicyFuture, SpeechContext, SpeechPolicy, StreamOutcome, StreamPermit,
};

/// Smallest `Retry-After` in seconds (ARCHITECTURE section 8).
pub const RETRY_AFTER_MIN_SECS: u64 = 1;

/// Largest `Retry-After` in seconds (ARCHITECTURE section 8).
pub const RETRY_AFTER_MAX_SECS: u64 = 10;

/// `capacity_streams` in dev when nothing is configured (ARCHITECTURE section 18, dev column of
/// `YUYIN_CAPACITY_STREAMS`). Never used outside dev.
pub const DEV_CAPACITY_STREAMS: usize = 8;

/// Assumed milliseconds of audio per billed code point, used only to estimate how long an
/// active stream has left for the `Retry-After` hint. It does not affect capacity or billing.
/// The real remaining time is unknown until synthesis ends; a wrong estimate only moves a
/// retry hint inside the 1 to 10 s clamp. Replace it with a measured value when S3-T13 reports one.
pub const ESTIMATED_AUDIO_MS_PER_CHAR: u64 = 70;

/// Why a request was turned away. T12 labels `yuyin_rejected_total` with [`Self::label`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// Every admission slot was taken.
    AtCapacity,
    /// The worker queue was full after admission.
    QueueFull,
    /// The node is draining (S3-T10) and admits nothing.
    Draining,
}

impl RejectReason {
    const ALL: [Self; 3] = [Self::AtCapacity, Self::QueueFull, Self::Draining];

    /// Metric label value.
    #[must_use]
    #[allow(dead_code)] // read by drain (S3-T10) and metrics (S3-T12)
    pub fn label(self) -> &'static str {
        match self {
            Self::AtCapacity => "at_capacity",
            Self::QueueFull => "queue_full",
            Self::Draining => "draining",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::AtCapacity => 0,
            Self::QueueFull => 1,
            Self::Draining => 2,
        }
    }
}

/// Point-in-time reading for drain and metrics.
#[allow(dead_code)] // read by drain (S3-T10) and metrics (S3-T12)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionSnapshot {
    /// Streams holding a permit now (`yuyin_active_streams`).
    pub active: usize,
    /// Configured capacity (`yuyin_capacity_streams`).
    pub capacity: usize,
}

/// Where a capacity value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapacitySource {
    /// The measured entry of `config/capacity.toml`.
    Measured,
    /// `YUYIN_CAPACITY_STREAMS`, at or below the measured entry or with none to compare to.
    Override,
    /// `YUYIN_CAPACITY_STREAMS` was above the measured entry and was lowered to it.
    OverrideClamped,
    /// The dev default.
    DevDefault,
}

/// A resolved `capacity_streams`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    /// Concurrent streams admitted.
    pub streams: usize,
    /// Where it came from.
    pub source: CapacitySource,
}

/// Why capacity could not be resolved.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CapacityError {
    /// `YUYIN_CAPACITY_STREAMS` is not a positive integer.
    #[error("YUYIN_CAPACITY_STREAMS must be a positive integer")]
    InvalidOverride,
    /// The capacity file is not valid TOML.
    #[error("capacity file is not valid TOML")]
    InvalidFile,
    /// The entry for the instance class has no positive integer `capacity_streams`.
    #[error("capacity entry for the instance class has no positive integer capacity_streams")]
    InvalidEntry,
    /// Outside dev there is nothing measured and no override.
    #[error(
        "no measured capacity_streams for this instance class and no YUYIN_CAPACITY_STREAMS; \
         run the benchmark harness for it (S3-T13)"
    )]
    NotMeasured,
}

/// Resolves `capacity_streams`.
///
/// `file` is the text of `config/capacity.toml` (a top-level table per instance class, each
/// with an integer `capacity_streams`); `class` is the instance class; `override_value` is
/// `YUYIN_CAPACITY_STREAMS`. The override replaces the measured value but never raises it above
/// it (NFR-003). With no measured entry, an override is used as given, dev falls back to
/// [`DEV_CAPACITY_STREAMS`], and anything else is an error: this function never invents a number.
///
/// # Errors
///
/// A [`CapacityError`] naming what is wrong.
pub fn resolve_capacity(
    file: Option<&str>,
    class: Option<&str>,
    override_value: Option<&str>,
    dev: bool,
) -> Result<Capacity, CapacityError> {
    let measured = match (file, class) {
        (Some(file), Some(class)) => measured_capacity(file, class)?,
        _ => None,
    };
    let requested = override_value.map(parse_positive).transpose()?;
    Ok(match (requested, measured) {
        (Some(wanted), Some(limit)) if wanted > limit => Capacity {
            streams: limit,
            source: CapacitySource::OverrideClamped,
        },
        (Some(streams), _) => Capacity {
            streams,
            source: CapacitySource::Override,
        },
        (None, Some(streams)) => Capacity {
            streams,
            source: CapacitySource::Measured,
        },
        (None, None) if dev => Capacity {
            streams: DEV_CAPACITY_STREAMS,
            source: CapacitySource::DevDefault,
        },
        (None, None) => return Err(CapacityError::NotMeasured),
    })
}

fn parse_positive(value: &str) -> Result<usize, CapacityError> {
    match value.trim().parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(CapacityError::InvalidOverride),
    }
}

/// The `capacity_streams` of `class` in the capacity file; `None` when the file has no such
/// entry (a placeholder file has none).
fn measured_capacity(file: &str, class: &str) -> Result<Option<usize>, CapacityError> {
    let table: toml::Table = file.parse().map_err(|_| CapacityError::InvalidFile)?;
    let Some(entry) = table.get(class) else {
        return Ok(None);
    };
    entry
        .get("capacity_streams")
        .and_then(toml::Value::as_integer)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
        .map(Some)
        .ok_or(CapacityError::InvalidEntry)
}

/// Median of `remaining`, rounded up to whole seconds and clamped to 1 to 10 (ARCHITECTURE
/// section 8). An empty slice gives the minimum.
#[must_use]
pub fn retry_after_secs(remaining: &mut [Duration]) -> u64 {
    if remaining.is_empty() {
        return RETRY_AFTER_MIN_SECS;
    }
    remaining.sort_unstable();
    let median = remaining[remaining.len() / 2];
    let secs = median.as_secs() + u64::from(median.subsec_nanos() > 0);
    secs.clamp(RETRY_AFTER_MIN_SECS, RETRY_AFTER_MAX_SECS)
}

struct ActiveStream {
    started: Instant,
    estimated: Duration,
}

struct Shared {
    #[allow(dead_code)] // read by drain (S3-T10) and metrics (S3-T12)
    capacity: usize,
    slots: Arc<Semaphore>,
    active: Mutex<HashMap<u64, ActiveStream>>,
    next_id: AtomicU64,
    rejected: [AtomicU64; RejectReason::ALL.len()],
    drain: Drain,
}

/// The admission controller. Clones share state.
#[derive(Clone)]
pub struct Admission {
    shared: Arc<Shared>,
}

impl Admission {
    /// A controller admitting at most `capacity` concurrent streams.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            shared: Arc::new(Shared {
                capacity,
                slots: Arc::new(Semaphore::new(capacity)),
                active: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(0),
                rejected: std::array::from_fn(|_| AtomicU64::new(0)),
                drain: Drain::new(),
            }),
        }
    }

    /// Resolves capacity from `cfg` (capacity file, instance class, env override, dev flag) and
    /// builds the controller.
    ///
    /// # Errors
    ///
    /// When the file is unreadable or invalid, the override is invalid, or capacity is unknown
    /// outside dev.
    pub fn from_config(cfg: &ServeConfig) -> anyhow::Result<Self> {
        let file = match std::fs::read_to_string(&cfg.capacity_file) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(anyhow::Error::new(e).context("reading the capacity file"));
            }
        };
        let capacity = resolve_capacity(
            file.as_deref(),
            cfg.instance_class.as_deref(),
            cfg.capacity_streams.as_deref(),
            cfg.is_dev(),
        )?;
        match capacity.source {
            CapacitySource::OverrideClamped => tracing::warn!(
                capacity_streams = capacity.streams,
                "YUYIN_CAPACITY_STREAMS is above the measured capacity, using the measured value"
            ),
            CapacitySource::Override => tracing::warn!(
                capacity_streams = capacity.streams,
                "capacity_streams set by YUYIN_CAPACITY_STREAMS"
            ),
            CapacitySource::Measured | CapacitySource::DevDefault => {
                tracing::info!(capacity_streams = capacity.streams, source = ?capacity.source, "admission capacity");
            }
        }
        Ok(Self::new(capacity.streams))
    }

    /// Streams now holding a permit, and the capacity. Read by drain (T10) and metrics (T12).
    #[must_use]
    #[allow(dead_code)] // read by drain (S3-T10) and metrics (S3-T12)
    pub fn snapshot(&self) -> AdmissionSnapshot {
        let capacity = self.shared.capacity;
        AdmissionSnapshot {
            active: capacity.saturating_sub(self.shared.slots.available_permits()),
            capacity,
        }
    }

    /// Requests turned away for `reason` since start. Read by metrics (T12).
    #[must_use]
    #[allow(dead_code)] // read by drain (S3-T10) and metrics (S3-T12)
    pub fn rejected(&self, reason: RejectReason) -> u64 {
        self.shared.rejected[reason.index()].load(Ordering::Relaxed)
    }

    /// The drain state this controller honours: once draining, nothing more is admitted.
    #[must_use]
    pub fn drain(&self) -> &Drain {
        &self.shared.drain
    }

    /// `Retry-After` for a rejection now: the median estimated remaining time of active
    /// streams, clamped to 1 to 10 s.
    #[must_use]
    pub fn retry_after_secs(&self) -> u64 {
        let mut remaining: Vec<Duration> = self
            .shared
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(|s| s.estimated.saturating_sub(s.started.elapsed()))
            .collect();
        retry_after_secs(&mut remaining)
    }

    /// Counts a rejection that happened after admission (a full worker queue).
    pub fn record_rejection(&self, reason: RejectReason) {
        self.shared.rejected[reason.index()].fetch_add(1, Ordering::Relaxed);
    }

    fn admit(&self, chars: usize) -> Result<Box<dyn StreamPermit>, crate::errors::ApiError> {
        let Ok(slot) = Arc::clone(&self.shared.slots).try_acquire_owned() else {
            if self.shared.drain.is_draining() {
                self.record_rejection(RejectReason::Draining);
                return Err(draining(self.retry_after_secs()));
            }
            self.record_rejection(RejectReason::AtCapacity);
            return Err(at_capacity(self.retry_after_secs()));
        };
        // Checked after the slot is taken: the drain wait reads the held slots, so a request
        // that gets past this check is counted by the wait, and one that does not gives its
        // slot back before it was ever active.
        if self.shared.drain.is_draining() {
            drop(slot);
            self.record_rejection(RejectReason::Draining);
            return Err(draining(self.retry_after_secs()));
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let per_char = Duration::from_millis(ESTIMATED_AUDIO_MS_PER_CHAR);
        let estimated = per_char.saturating_mul(u32::try_from(chars).unwrap_or(u32::MAX));
        self.shared
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                id,
                ActiveStream {
                    started: Instant::now(),
                    estimated,
                },
            );
        Ok(Box::new(AdmissionPermit {
            shared: Arc::clone(&self.shared),
            id,
            _slot: slot,
        }))
    }
}

impl SpeechPolicy for Admission {
    fn begin<'a>(&'a self, ctx: &'a SpeechContext<'a>) -> PolicyFuture<'a> {
        let result = self.admit(ctx.chars);
        Box::pin(async move { result })
    }
}

struct AdmissionPermit {
    shared: Arc<Shared>,
    id: u64,
    _slot: OwnedSemaphorePermit,
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        // The registry entry goes first; the slot is released when the field drops after this.
        self.shared
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

impl StreamPermit for AdmissionPermit {
    fn settle(self: Box<Self>, _outcome: &StreamOutcome) {}
}

#[cfg(test)]
#[allow(
    non_snake_case,
    reason = "test names follow docs/SPRINT_PLAN.md S3-T09 exactly"
)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::Router;
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use tower::ServiceExt;
    use yuyin_engine::fake::{FakeConfig, FakeEngine};
    use yuyin_engine::pool::{PoolConfig, WorkerPool};
    use yuyin_engine::registry::VoiceRegistry;
    use yuyin_gateway::pipeline::{Pipeline, PipelineConfig};

    use super::*;
    use crate::rest::test_support::{token, TableVerifier};
    use crate::rest::{router, AppState};
    use crate::speech::test_support::CATALOGUE;

    const CAPACITY_FILE: &str = "[class-small]\ncapacity_streams = 3\nmeasured_by = \"x\"\n\n[class-big]\ncapacity_streams = 12\n";

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    // ---- unit: capacity resolution

    #[test]
    fn unit_gateway_admission_envoverride_replacesconfigvalue() {
        let c = resolve_capacity(Some(CAPACITY_FILE), Some("class-big"), Some("5"), false).unwrap();
        assert_eq!(c.streams, 5);
        assert_eq!(c.source, CapacitySource::Override);
    }

    #[test]
    fn unit_gateway_admission_capacity_loadedbyinstanceclass() {
        let small = resolve_capacity(Some(CAPACITY_FILE), Some("class-small"), None, false);
        assert_eq!(small.unwrap().streams, 3);
        let big = resolve_capacity(Some(CAPACITY_FILE), Some("class-big"), None, false);
        let big = big.unwrap();
        assert_eq!((big.streams, big.source), (12, CapacitySource::Measured));
    }

    #[test]
    fn unit_gateway_admission_envoverride_cannotexceedmeasured() {
        let c = resolve_capacity(Some(CAPACITY_FILE), Some("class-small"), Some("99"), false);
        let c = c.unwrap();
        assert_eq!((c.streams, c.source), (3, CapacitySource::OverrideClamped));
    }

    #[test]
    fn unit_gateway_admission_capacity_unmeasuredoutsidedevisanerror() {
        for (file, class) in [
            (None, None),
            (Some(CAPACITY_FILE), None),
            (Some(CAPACITY_FILE), Some("class-unknown")),
            (Some("# placeholder\n"), Some("class-big")),
        ] {
            let r = resolve_capacity(file, class, None, false);
            assert_eq!(r, Err(CapacityError::NotMeasured), "{file:?} {class:?}");
        }
    }

    #[test]
    fn unit_gateway_admission_capacity_devdefaultandoverridewithoutmeasured() {
        let d = resolve_capacity(None, None, None, true).unwrap();
        assert_eq!(
            (d.streams, d.source),
            (DEV_CAPACITY_STREAMS, CapacitySource::DevDefault)
        );
        let o = resolve_capacity(None, None, Some("2"), false).unwrap();
        assert_eq!((o.streams, o.source), (2, CapacitySource::Override));
    }

    #[test]
    fn unit_gateway_admission_capacity_invalidinputsrejected() {
        for bad in ["0", "-1", "many", "", "1.5"] {
            let r = resolve_capacity(None, None, Some(bad), true);
            assert_eq!(r, Err(CapacityError::InvalidOverride), "{bad:?}");
        }
        let r = resolve_capacity(Some("not toml ["), Some("c"), None, true);
        assert_eq!(r, Err(CapacityError::InvalidFile));
        for entry in [
            "[c]\ncapacity_streams = 0\n",
            "[c]\ncapacity_streams = \"8\"\n",
            "[c]\nx = 1\n",
        ] {
            let r = resolve_capacity(Some(entry), Some("c"), None, true);
            assert_eq!(r, Err(CapacityError::InvalidEntry), "{entry:?}");
        }
    }

    #[test]
    fn unit_gateway_admission_fromconfig_readsfileforinstanceclass() {
        use clap::Parser;
        let dir = std::env::temp_dir().join(format!("yuyin-t09-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("capacity.toml");
        std::fs::write(&file, CAPACITY_FILE).unwrap();
        let path = file.to_str().unwrap();
        let cfg = |extra: &[&str]| {
            let mut args = vec!["serve", "--capacity-file", path];
            args.extend_from_slice(extra);
            ServeConfig::parse_from(args)
        };
        let small = Admission::from_config(&cfg(&["--instance-class", "class-small"]));
        assert_eq!(small.unwrap().snapshot().capacity, 3);
        let lowered = cfg(&["--instance-class", "class-big", "--capacity-streams", "4"]);
        assert_eq!(
            Admission::from_config(&lowered)
                .unwrap()
                .snapshot()
                .capacity,
            4
        );
        // Outside dev, a class with no measured entry does not start.
        assert!(Admission::from_config(&cfg(&["--instance-class", "nope"])).is_err());
        // A missing file is the same as an empty one.
        let missing = ServeConfig::parse_from(["serve", "--capacity-file", "/nonexistent/c.toml"]);
        assert!(Admission::from_config(&missing).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // ---- unit: Retry-After

    #[test]
    fn unit_gateway_retry_after_clamp_bounds() {
        assert_eq!(retry_after_secs(&mut [ms(100)]), 1);
        assert_eq!(retry_after_secs(&mut [ms(90_000)]), 10);
        assert_eq!(retry_after_secs(&mut []), 1);
    }

    #[test]
    fn unit_gateway_retry_after_medianroundedupinseconds() {
        // Median of 1.2 s, 4.0 s, 60 s is 4 s; of 1.2 s, 2.5 s, 60 s is 2.5 s, rounded up to 3.
        assert_eq!(retry_after_secs(&mut [ms(60_000), ms(1_200), ms(4_000)]), 4);
        assert_eq!(retry_after_secs(&mut [ms(2_500), ms(60_000), ms(1_200)]), 3);
    }

    #[test]
    fn unit_gateway_admission_rejectreason_labels() {
        assert_eq!(RejectReason::AtCapacity.label(), "at_capacity");
        assert_eq!(RejectReason::QueueFull.label(), "queue_full");
    }

    // ---- unit: permit lifetime

    fn ctx(chars: usize) -> SpeechContext<'static> {
        SpeechContext {
            key_id: "k",
            test_mode: true,
            request_id: "r",
            voice: "v",
            format: crate::speech::AudioFormat::Pcm,
            chars,
        }
    }

    #[tokio::test]
    async fn unit_gateway_admission_permit_releasedexactlyonceoneverypath() {
        let a = Admission::new(1);
        let outcome = StreamOutcome {
            termination: crate::speech::Termination::Completed,
            chars_reserved: 1,
            chars_billed: 1,
            ttfa: None,
        };
        // Settled.
        let p = a.begin(&ctx(1)).await.unwrap();
        assert_eq!(a.snapshot().active, 1);
        p.settle(&outcome);
        assert_eq!(a.snapshot().active, 0);
        // Dropped without settle (handler future dropped).
        let p = a.begin(&ctx(1)).await.unwrap();
        drop(p);
        assert_eq!(a.snapshot().active, 0);
        // Aborted task.
        let p = a.begin(&ctx(1)).await.unwrap();
        let task = tokio::spawn(async move {
            let _held = p;
            std::future::pending::<()>().await;
        });
        task.abort();
        let _ = task.await;
        assert_eq!(a.snapshot().active, 0);
        // Panicking task.
        let p = a.begin(&ctx(1)).await.unwrap();
        let task = tokio::spawn(async move {
            let _held = p;
            panic!("boom");
        });
        assert!(task.await.is_err());
        assert_eq!(a.snapshot().active, 0);
        // The slot is whole again: exactly one admit succeeds, never two.
        let first = a.begin(&ctx(1)).await;
        let second = a.begin(&ctx(1)).await;
        assert!(first.is_ok() && second.is_err());
    }

    #[tokio::test]
    async fn unit_gateway_admission_rejection_countedandretryafterclamped() {
        let a = Admission::new(1);
        let _held = a.begin(&ctx(1)).await.unwrap();
        let err = a.begin(&ctx(1)).await.err().unwrap();
        assert_eq!(a.rejected(RejectReason::AtCapacity), 1);
        assert_eq!(a.rejected(RejectReason::QueueFull), 0);
        assert!((RETRY_AFTER_MIN_SECS..=RETRY_AFTER_MAX_SECS).contains(&a.retry_after_secs()));
        let _ = err;
    }

    // DR-02: a draining node admits nothing, counts the refusal and reserves nothing.
    #[tokio::test]
    async fn unit_gateway_admission_draining_refusesandcounts() {
        let a = Admission::new(4);
        let held = a.begin(&ctx(1)).await.unwrap();
        a.drain().drain(|| 1, Duration::ZERO).await;
        assert!(a.drain().is_draining());
        let err = a.begin(&ctx(1)).await.err().unwrap();
        assert_eq!(err.code(), crate::errors::ErrorCode::AtCapacity);
        assert_eq!(a.rejected(RejectReason::Draining), 1);
        assert_eq!(a.rejected(RejectReason::AtCapacity), 0);
        assert_eq!(
            a.snapshot().active,
            1,
            "only the running stream holds a slot"
        );
        drop(held);
        let err = a.begin(&ctx(1)).await.err().unwrap();
        assert_eq!(err.code(), crate::errors::ErrorCode::AtCapacity);
        assert_eq!(a.rejected(RejectReason::Draining), 2);
        assert_eq!(a.snapshot().active, 0);
    }

    // ---- integration through the router

    struct Rig {
        app: Router,
        admission: Admission,
        _pool: WorkerPool,
    }

    fn rig(capacity: Option<usize>, workers: usize) -> Rig {
        let mut config = PoolConfig::new(workers).with_queue_capacity(32);
        config.pin_cores = false;
        let pool =
            WorkerPool::start(Arc::new(FakeEngine::new(FakeConfig::default())), config).unwrap();
        let verifier = TableVerifier(HashMap::from([(token("a"), "key-a".to_owned())]));
        let admission = Admission::new(capacity.unwrap_or(usize::MAX >> 4));
        let mut state = AppState::new(
            VoiceRegistry::parse(CATALOGUE).unwrap(),
            "https://api.example.test/",
            Arc::new(verifier),
        )
        .with_pipeline(Pipeline::new(
            pool.handle().clone(),
            PipelineConfig::default(),
        ));
        if capacity.is_some() {
            state = state.with_admission(admission.clone());
        }
        Rig {
            app: router(state),
            admission,
            _pool: pool,
        }
    }

    async fn post(app: &Router, text: &str, format: &str) -> axum::response::Response {
        let body = json!({ "text": text, "voice": "hi-f-one", "format": format }).to_string();
        let req = Request::builder()
            .method("POST")
            .uri("/v1/speech")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {}", token("a")))
            .body(Body::from(body))
            .unwrap();
        app.clone().oneshot(req).await.unwrap()
    }

    /// About 600 code points: far more audio than the bounded body buffers hold, so an
    /// unread stream stays active.
    fn long_text() -> String {
        "नमस्ते दुनिया, यह एक लंबा वाक्य है। Hello world, this is a sentence. "
            .repeat(10)
            .chars()
            .take(600)
            .collect()
    }

    #[tokio::test]
    async fn integration_gateway_admission_atcapacity_503withretryafterzerobytes() {
        let rig = rig(Some(2), 2);
        let text = long_text();
        let first = post(&rig.app, &text, "pcm").await;
        let second = post(&rig.app, &text, "pcm").await;
        assert_eq!(
            (first.status(), second.status()),
            (StatusCode::OK, StatusCode::OK)
        );
        assert_eq!(rig.admission.snapshot().active, 2);

        let started = std::time::Instant::now();
        let third = post(&rig.app, &text, "pcm").await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "rejection must not queue"
        );
        assert_eq!(third.status(), StatusCode::SERVICE_UNAVAILABLE);
        let retry: u64 = third.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=10).contains(&retry), "{retry}");
        assert_eq!(third.headers()[header::CONTENT_TYPE], "application/json");
        let bytes = third.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "at_capacity");
        assert_eq!(body["error"]["retry_after"], retry);
        // Nothing but the JSON error: no PCM bytes.
        assert!(bytes.len() < 512, "{} bytes", bytes.len());
        assert_eq!(rig.admission.rejected(RejectReason::AtCapacity), 1);
        assert_eq!(rig.admission.snapshot().active, 2);

        // Finishing the active streams frees both slots.
        for res in [first, second] {
            let _ = res.into_body().collect().await.unwrap();
        }
        for _ in 0..200 {
            if rig.admission.snapshot().active == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(rig.admission.snapshot().active, 0);
        assert_eq!(post(&rig.app, "नमस्ते", "pcm").await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn integration_gateway_admission_atcapacity_activestreamsbyteidentical() {
        let text = long_text();
        for format in ["pcm", "wav", "opus"] {
            // Reference: an unloaded run, no admission, nothing else running.
            let unloaded = rig(None, 1);
            let reference = post(&unloaded.app, &text, format).await;
            assert_eq!(reference.status(), StatusCode::OK);
            let reference = reference.into_body().collect().await.unwrap().to_bytes();
            assert!(
                reference.len() > 10_000,
                "{format}: {} bytes",
                reference.len()
            );

            // Loaded: two active streams at capacity, rejections arriving while they run.
            let loaded = rig(Some(2), 2);
            let a = post(&loaded.app, &text, format).await;
            let b = post(&loaded.app, &text, format).await;
            assert_eq!((a.status(), b.status()), (StatusCode::OK, StatusCode::OK));
            for _ in 0..5 {
                let rejected = post(&loaded.app, &text, format).await;
                assert_eq!(rejected.status(), StatusCode::SERVICE_UNAVAILABLE);
            }
            let a = a.into_body().collect().await.unwrap().to_bytes();
            let b = b.into_body().collect().await.unwrap().to_bytes();
            assert!(
                a == reference,
                "{format}: first active stream differs ({} vs {})",
                a.len(),
                reference.len()
            );
            assert!(
                b == reference,
                "{format}: second active stream differs ({} vs {})",
                b.len(),
                reference.len()
            );
        }
    }
}
