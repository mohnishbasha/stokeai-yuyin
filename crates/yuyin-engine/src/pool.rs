//! Fixed-size worker pool: dedicated OS threads that run synthesis jobs.
//!
//! See docs/ARCHITECTURE.md section 6 (threading model). Synthesis is CPU-bound,
//! so it never runs on the async runtime. A [`WorkerPool`] owns `workers` named
//! OS threads (`yuyin-worker-{n}`), each pinned to one allotted core where the
//! OS allows it. Jobs wait in one bounded FIFO queue; there is no unbounded
//! queue anywhere.
//!
//! A [`Job`] is one segment: the engine input, a cancellation token, a sink
//! for PCM chunks, and a `done` callback that receives the [`JobOutcome`]. The
//! sink and the callback run on the worker thread, so they may block (for
//! example on a bounded channel), which applies backpressure to that job only.
//!
//! Failure handling:
//!
//! - A job whose token is cancelled before a worker takes it is reported as
//!   [`JobOutcome::Cancelled`] without calling the engine.
//! - A panic in the engine (or in the job callbacks) is caught with
//!   `catch_unwind` at the pool boundary. The job reports
//!   [`JobOutcome::Panicked`], `panics_total` grows, and the worker thread is
//!   replaced by a fresh one on the same core (`restarts_total` grows), because
//!   thread-local engine state may be inconsistent after a panic.
//! - On shutdown, jobs still queued are dropped without their `done` callback
//!   being called. Callers detect this by the callback being dropped.

use std::collections::VecDeque;
use std::fmt;
use std::num::NonZeroUsize;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use crate::traits::{
    CancellationToken, EngineError, SegmentInput, SegmentStats, SinkClosed, SynthOptions,
    SynthesisEngine, VoiceId,
};

/// Environment variable holding the worker count (ARCHITECTURE section 6).
pub const WORKER_THREADS_ENV: &str = "YUYIN_WORKER_THREADS";

/// Name prefix of every worker thread. The worker index follows it.
pub const WORKER_THREAD_PREFIX: &str = "yuyin-worker-";

/// Default bound of the job queue. Each stream holds at most one queued job
/// (ARCHITECTURE section 7), so this bounds admitted streams per node. Admission
/// (S3-T09) sets it to at least `capacity_streams`.
pub const DEFAULT_QUEUE_CAPACITY: usize = 1_024;

/// Receives PCM f32 chunks from the engine. Runs on the worker thread.
pub type AudioSink = Box<dyn FnMut(&[f32]) -> Result<(), SinkClosed> + Send>;

/// Receives the outcome of a job. Runs on the worker thread, exactly once,
/// unless the job is dropped unrun at shutdown.
pub type JobDone = Box<dyn FnOnce(JobOutcome) + Send>;

/// Called on the worker thread just before the engine starts a job (not for a job skipped
/// because it was cancelled while queued). The gateway uses it to end the queue-wait span.
pub type JobStart = Box<dyn FnOnce() + Send>;

/// Pool settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolConfig {
    /// Number of worker threads, normally one per allotted core.
    pub workers: NonZeroUsize,
    /// Maximum number of jobs waiting for a worker.
    pub queue_capacity: NonZeroUsize,
    /// Pin worker `n` to allotted core `n mod cores`. Best effort: a no-op where
    /// the OS does not support thread affinity.
    pub pin_cores: bool,
}

impl PoolConfig {
    /// `workers` threads (at least 1), the default queue bound, pinning on.
    #[must_use]
    pub fn new(workers: usize) -> Self {
        Self {
            workers: NonZeroUsize::new(workers).unwrap_or(NonZeroUsize::MIN),
            queue_capacity: NonZeroUsize::new(DEFAULT_QUEUE_CAPACITY).unwrap_or(NonZeroUsize::MIN),
            pin_cores: true,
        }
    }

    /// Same config with a different queue bound (at least 1).
    #[must_use]
    pub fn with_queue_capacity(self, capacity: usize) -> Self {
        Self {
            queue_capacity: NonZeroUsize::new(capacity).unwrap_or(NonZeroUsize::MIN),
            ..self
        }
    }

    /// Config from the value of [`WORKER_THREADS_ENV`]. Unset or blank means one
    /// worker per core the process may use.
    ///
    /// # Errors
    ///
    /// [`PoolError::InvalidWorkerThreads`] when the value is not a positive integer.
    pub fn from_env_value(value: Option<&str>) -> Result<Self, PoolError> {
        match value.map(str::trim).filter(|v| !v.is_empty()) {
            None => Ok(Self::new(
                thread::available_parallelism().map_or(1, NonZeroUsize::get),
            )),
            Some(v) => v
                .parse::<NonZeroUsize>()
                .map(|n| Self::new(n.get()))
                .map_err(|_| PoolError::InvalidWorkerThreads(v.to_owned())),
        }
    }
}

impl Default for PoolConfig {
    /// One worker per core the process may use.
    fn default() -> Self {
        Self::new(thread::available_parallelism().map_or(1, NonZeroUsize::get))
    }
}

/// Pool failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolError {
    /// The job queue is at `queue_capacity`.
    QueueFull,
    /// The pool is shutting down and accepts no jobs.
    ShuttingDown,
    /// A worker thread could not be spawned.
    Spawn(String),
    /// The configured worker count is not a positive integer.
    InvalidWorkerThreads(String),
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueFull => f.write_str("worker pool queue is full"),
            Self::ShuttingDown => f.write_str("worker pool is shutting down"),
            Self::Spawn(msg) => write!(f, "cannot spawn worker thread: {msg}"),
            Self::InvalidWorkerThreads(v) => {
                write!(
                    f,
                    "{WORKER_THREADS_ENV} must be a positive integer, got {v:?}"
                )
            }
        }
    }
}

impl std::error::Error for PoolError {}

/// A job the pool did not accept, and why.
#[derive(Debug)]
pub struct Rejected {
    /// Why the job was refused.
    pub error: PoolError,
    /// The job, unrun.
    pub job: Box<Job>,
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for Rejected {}

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    /// The engine finished the segment.
    Finished(SegmentStats),
    /// The token was cancelled, before or during synthesis.
    Cancelled,
    /// The engine returned an error other than cancellation.
    Failed(EngineError),
    /// The engine panicked. The worker that ran it has been replaced.
    Panicked,
}

/// One segment to synthesise.
pub struct Job {
    /// Engine input.
    pub segment: SegmentInput,
    /// Voice to speak with.
    pub voice: VoiceId,
    /// Synthesis options.
    pub opts: SynthOptions,
    /// Checked before the engine is called and by the engine itself.
    pub cancel: CancellationToken,
    /// Receives PCM chunks.
    pub sink: AudioSink,
    /// Receives the outcome.
    pub done: JobDone,
    /// Called on the worker thread when the engine is about to run, if set.
    pub on_start: Option<JobStart>,
}

impl fmt::Debug for Job {
    // Request text is never printed, only its length.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Job")
            .field("text_chars", &self.segment.text.chars().count())
            .field("voice", &self.voice)
            .field("opts", &self.opts)
            .field("cancelled", &self.cancel.is_cancelled())
            .finish_non_exhaustive()
    }
}

struct State {
    queue: VecDeque<Job>,
    shutdown: bool,
    handles: Vec<JoinHandle<()>>,
}

struct Inner {
    engine: Arc<dyn SynthesisEngine>,
    config: PoolConfig,
    state: Mutex<State>,
    available: Condvar,
    cores: Vec<core_affinity::CoreId>,
    live: AtomicUsize,
    busy: AtomicUsize,
    pinned: AtomicUsize,
    panics: AtomicU64,
    restarts: AtomicU64,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        // No code panics while holding this lock, so poisoning carries no meaning here.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Blocks until a job is queued. `None` once the pool is shutting down.
    fn next_job(&self) -> Option<Job> {
        let mut state = self.lock();
        loop {
            if state.shutdown {
                return None;
            }
            if let Some(job) = state.queue.pop_front() {
                return Some(job);
            }
            state = self
                .available
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Pins the current thread to the core for worker `index`. Returns whether it worked.
    fn pin(&self, index: usize) -> bool {
        if self.cores.is_empty() {
            return false;
        }
        core_affinity::set_for_current(self.cores[index % self.cores.len()])
    }
}

/// Counts a worker as live while it exists.
struct LiveGuard {
    inner: Arc<Inner>,
    pinned: bool,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        if self.pinned {
            self.inner.pinned.fetch_sub(1, Ordering::AcqRel);
        }
        self.inner.live.fetch_sub(1, Ordering::AcqRel);
    }
}

fn spawn_worker(inner: &Arc<Inner>, index: usize) -> Result<JoinHandle<()>, PoolError> {
    let worker_inner = Arc::clone(inner);
    // Counted before the thread starts so `live_workers` never under-reports a spawn.
    inner.live.fetch_add(1, Ordering::AcqRel);
    thread::Builder::new()
        .name(format!("{WORKER_THREAD_PREFIX}{index}"))
        .spawn(move || worker_main(&worker_inner, index))
        .map_err(|e| {
            inner.live.fetch_sub(1, Ordering::AcqRel);
            PoolError::Spawn(e.to_string())
        })
}

fn worker_main(inner: &Arc<Inner>, index: usize) {
    let pinned = inner.config.pin_cores && inner.pin(index);
    if pinned {
        inner.pinned.fetch_add(1, Ordering::AcqRel);
    }
    let guard = LiveGuard {
        inner: Arc::clone(inner),
        pinned,
    };
    while let Some(job) = inner.next_job() {
        if run_job(inner, job) {
            inner.panics.fetch_add(1, Ordering::AcqRel);
            tracing::error!(worker = index, "worker panicked; replacing it");
            // Leave the live count before the replacement joins it.
            drop(guard);
            replace_worker(inner, index);
            return;
        }
    }
}

/// Runs one job. Returns true when it panicked.
fn run_job(inner: &Inner, job: Job) -> bool {
    let Job {
        segment,
        voice,
        opts,
        cancel,
        mut sink,
        done,
        on_start,
    } = job;
    if cancel.is_cancelled() {
        drop(sink);
        return call_done(done, JobOutcome::Cancelled);
    }
    inner.busy.fetch_add(1, Ordering::AcqRel);
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        if let Some(on_start) = on_start {
            on_start();
        }
        inner
            .engine
            .synthesise(&segment, &voice, &opts, &cancel, &mut *sink)
    }));
    inner.busy.fetch_sub(1, Ordering::AcqRel);
    drop(sink);
    let outcome = match result {
        Ok(Ok(stats)) => JobOutcome::Finished(stats),
        Ok(Err(EngineError::Cancelled)) => JobOutcome::Cancelled,
        Ok(Err(e)) => JobOutcome::Failed(e),
        Err(_) => JobOutcome::Panicked,
    };
    let engine_panicked = outcome == JobOutcome::Panicked;
    call_done(done, outcome) || engine_panicked
}

/// Calls `done`, catching a panic in it. Returns true when it panicked.
fn call_done(done: JobDone, outcome: JobOutcome) -> bool {
    panic::catch_unwind(AssertUnwindSafe(move || done(outcome))).is_err()
}

fn replace_worker(inner: &Arc<Inner>, index: usize) {
    let mut state = inner.lock();
    if state.shutdown {
        return;
    }
    match spawn_worker(inner, index) {
        Ok(handle) => {
            state.handles.push(handle);
            inner.restarts.fetch_add(1, Ordering::AcqRel);
        }
        Err(e) => tracing::error!(worker = index, error = %e, "cannot replace worker"),
    }
}

/// Clonable handle to a running pool: submits jobs and reads its gauges.
#[derive(Clone)]
pub struct PoolHandle {
    inner: Arc<Inner>,
}

impl fmt::Debug for PoolHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PoolHandle")
            .field("config", &self.inner.config)
            .field("live_workers", &self.live_workers())
            .field("queue_depth", &self.queue_depth())
            .finish_non_exhaustive()
    }
}

impl PoolHandle {
    /// Queues a job without blocking.
    ///
    /// # Errors
    ///
    /// [`PoolError::QueueFull`] at `queue_capacity`, [`PoolError::ShuttingDown`]
    /// after shutdown began. The job comes back in the [`Rejected`] value, so the
    /// caller decides when it is dropped.
    pub fn try_submit(&self, job: Job) -> Result<(), Rejected> {
        let mut state = self.inner.lock();
        let error = if state.shutdown {
            Some(PoolError::ShuttingDown)
        } else if state.queue.len() >= self.inner.config.queue_capacity.get() {
            Some(PoolError::QueueFull)
        } else {
            None
        };
        if let Some(error) = error {
            drop(state);
            return Err(Rejected {
                error,
                job: Box::new(job),
            });
        }
        state.queue.push_back(job);
        drop(state);
        self.inner.available.notify_one();
        Ok(())
    }

    /// The pool's settings.
    #[must_use]
    pub fn config(&self) -> PoolConfig {
        self.inner.config
    }

    /// The engine the workers run.
    #[must_use]
    pub fn engine(&self) -> &Arc<dyn SynthesisEngine> {
        &self.inner.engine
    }

    /// Output sample rate of the engine in Hz.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.inner.engine.sample_rate()
    }

    /// Worker threads currently alive. Equals `config().workers` in steady state.
    #[must_use]
    pub fn live_workers(&self) -> usize {
        self.inner.live.load(Ordering::Acquire)
    }

    /// Workers currently inside the engine.
    #[must_use]
    pub fn busy_workers(&self) -> usize {
        self.inner.busy.load(Ordering::Acquire)
    }

    /// Live workers whose core pinning succeeded.
    #[must_use]
    pub fn pinned_workers(&self) -> usize {
        self.inner.pinned.load(Ordering::Acquire)
    }

    /// Jobs waiting for a worker.
    #[must_use]
    pub fn queue_depth(&self) -> usize {
        self.inner.lock().queue.len()
    }

    /// Engine or callback panics caught since start (`yuyin_worker_panics_total`).
    #[must_use]
    pub fn panics_total(&self) -> u64 {
        self.inner.panics.load(Ordering::Acquire)
    }

    /// Workers replaced after a panic since start.
    #[must_use]
    pub fn restarts_total(&self) -> u64 {
        self.inner.restarts.load(Ordering::Acquire)
    }
}

/// Owner of the worker threads. Dropping it shuts the pool down and joins them.
#[derive(Debug)]
pub struct WorkerPool {
    handle: PoolHandle,
}

impl WorkerPool {
    /// Spawns `config.workers` worker threads running `engine`.
    ///
    /// # Errors
    ///
    /// [`PoolError::Spawn`] when a thread cannot be created. Threads already
    /// started are shut down first.
    pub fn start(engine: Arc<dyn SynthesisEngine>, config: PoolConfig) -> Result<Self, PoolError> {
        let cores = if config.pin_cores {
            core_affinity::get_core_ids().unwrap_or_default()
        } else {
            Vec::new()
        };
        let inner = Arc::new(Inner {
            engine,
            config,
            state: Mutex::new(State {
                queue: VecDeque::new(),
                shutdown: false,
                handles: Vec::with_capacity(config.workers.get()),
            }),
            available: Condvar::new(),
            cores,
            live: AtomicUsize::new(0),
            busy: AtomicUsize::new(0),
            pinned: AtomicUsize::new(0),
            panics: AtomicU64::new(0),
            restarts: AtomicU64::new(0),
        });
        let pool = Self {
            handle: PoolHandle { inner },
        };
        for index in 0..config.workers.get() {
            let handle = spawn_worker(&pool.handle.inner, index)?;
            pool.handle.inner.lock().handles.push(handle);
        }
        Ok(pool)
    }

    /// A clonable handle for submitting jobs and reading gauges.
    #[must_use]
    pub fn handle(&self) -> &PoolHandle {
        &self.handle
    }

    /// Stops the workers and waits for them. Jobs still queued are dropped
    /// unrun; jobs in progress finish first.
    pub fn shutdown(self) {
        drop(self);
    }

    fn stop(&self) {
        let inner = &self.handle.inner;
        let dropped = {
            let mut state = inner.lock();
            state.shutdown = true;
            std::mem::take(&mut state.queue)
        };
        inner.available.notify_all();
        // Dropped outside the lock: a job's drop may run caller code.
        drop(dropped);
        let current = thread::current().id();
        loop {
            let handles = std::mem::take(&mut inner.lock().handles);
            if handles.is_empty() {
                break;
            }
            for handle in handles {
                if handle.thread().id() != current {
                    let _ = handle.join();
                }
            }
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::fake::{FakeConfig, FakeEngine};
    use crate::traits::{SegmentLang, VoiceInfo};

    const WAIT: Duration = Duration::from_secs(10);

    /// Wraps `FakeEngine`: records calls and threads, panics on text containing "kaboom".
    struct Probe {
        fake: FakeEngine,
        calls: AtomicUsize,
        threads: Mutex<Vec<String>>,
    }

    impl Probe {
        fn new(config: FakeConfig) -> Arc<Self> {
            Arc::new(Self {
                fake: FakeEngine::new(config),
                calls: AtomicUsize::new(0),
                threads: Mutex::new(Vec::new()),
            })
        }
    }

    impl SynthesisEngine for Probe {
        fn id(&self) -> &'static str {
            "probe"
        }
        fn voices(&self) -> &[VoiceInfo] {
            self.fake.voices()
        }
        fn sample_rate(&self) -> u32 {
            self.fake.sample_rate()
        }
        fn synthesise(
            &self,
            segment: &SegmentInput,
            voice: &VoiceId,
            opts: &SynthOptions,
            cancel: &CancellationToken,
            sink: &mut dyn FnMut(&[f32]) -> Result<(), SinkClosed>,
        ) -> Result<SegmentStats, EngineError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.threads
                .lock()
                .unwrap()
                .push(thread::current().name().unwrap_or("").to_owned());
            assert!(!segment.text.contains("kaboom"), "probe engine panic");
            self.fake.synthesise(segment, voice, opts, cancel, sink)
        }
        fn warmup(&self) -> Result<Duration, EngineError> {
            self.fake.warmup()
        }
    }

    fn job(text: &str, cancel: CancellationToken, tx: mpsc::Sender<JobOutcome>) -> Job {
        Job {
            segment: SegmentInput::new(text, SegmentLang::En),
            voice: VoiceId::new("fake-en"),
            opts: SynthOptions::default(),
            cancel,
            sink: Box::new(|_| Ok(())),
            done: Box::new(move |outcome| {
                let _ = tx.send(outcome);
            }),
            on_start: None,
        }
    }

    fn wait_until(what: &str, cond: impl Fn() -> bool) {
        let start = Instant::now();
        while !cond() {
            assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn unit_engine_pool_workers_dedicatedthreads_configuredcount() {
        let probe = Probe::new(FakeConfig {
            chunk_delay: Duration::from_millis(20),
            ..FakeConfig::default()
        });
        let pool = WorkerPool::start(probe.clone(), PoolConfig::new(3)).unwrap();
        let handle = pool.handle().clone();
        assert_eq!(handle.config().workers.get(), 3);
        wait_until("3 live workers", || handle.live_workers() == 3);
        // Three slow jobs at once must land on three distinct worker threads.
        let (tx, rx) = mpsc::channel();
        for _ in 0..3 {
            handle
                .try_submit(job("abc", CancellationToken::new(), tx.clone()))
                .unwrap();
        }
        for _ in 0..3 {
            assert!(matches!(
                rx.recv_timeout(WAIT).unwrap(),
                JobOutcome::Finished(_)
            ));
        }
        let mut names = probe.threads.lock().unwrap().clone();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 3, "{names:?}");
        let caller = thread::current().name().unwrap_or("").to_owned();
        for name in &names {
            assert!(name.starts_with(WORKER_THREAD_PREFIX), "{name}");
            assert_ne!(name, &caller);
        }
        // Pinning is best effort. Where the OS supports affinity (Linux) every worker is
        // pinned; elsewhere the count may be lower, but never above the live workers.
        assert!(handle.pinned_workers() <= 3);
        if cfg!(target_os = "linux") {
            assert_eq!(handle.pinned_workers(), 3);
        }
        pool.shutdown();
        assert_eq!(handle.live_workers(), 0);
        let rejected = handle
            .try_submit(job("a", CancellationToken::new(), tx))
            .unwrap_err();
        assert_eq!(rejected.error, PoolError::ShuttingDown);
        assert_eq!(rejected.to_string(), "worker pool is shutting down");
        assert_eq!(rejected.job.voice.as_str(), "fake-en");
    }

    #[test]
    fn unit_engine_pool_pinning_disabled_pins_nothing() {
        let config = PoolConfig {
            pin_cores: false,
            ..PoolConfig::new(2)
        };
        let pool = WorkerPool::start(Arc::new(FakeEngine::default()), config).unwrap();
        wait_until("2 live workers", || pool.handle().live_workers() == 2);
        assert_eq!(pool.handle().pinned_workers(), 0);
    }

    #[test]
    fn unit_engine_pool_queue_bounded_depthreported() {
        // One worker held busy by a slow job, a queue of two.
        let probe = Probe::new(FakeConfig {
            chunk_delay: Duration::from_millis(5),
            chunk_samples: 100,
            ..FakeConfig::default()
        });
        let pool = WorkerPool::start(probe, PoolConfig::new(1).with_queue_capacity(2)).unwrap();
        let handle = pool.handle().clone();
        let (tx, rx) = mpsc::channel();
        let slow = CancellationToken::new();
        handle
            .try_submit(job(&"a".repeat(50), slow.clone(), tx.clone()))
            .unwrap();
        wait_until("worker busy", || handle.busy_workers() == 1);
        handle
            .try_submit(job("b", CancellationToken::new(), tx.clone()))
            .unwrap();
        handle
            .try_submit(job("c", CancellationToken::new(), tx.clone()))
            .unwrap();
        assert_eq!(handle.queue_depth(), 2);
        assert_eq!(
            handle
                .try_submit(job("d", CancellationToken::new(), tx))
                .unwrap_err()
                .error,
            PoolError::QueueFull
        );
        slow.cancel();
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), JobOutcome::Cancelled);
        for _ in 0..2 {
            assert!(matches!(
                rx.recv_timeout(WAIT).unwrap(),
                JobOutcome::Finished(_)
            ));
        }
        assert_eq!(handle.queue_depth(), 0);
    }

    #[test]
    fn unit_engine_pool_cancelledjob_skippedbeforesynthesis() {
        let probe = Probe::new(FakeConfig {
            chunk_delay: Duration::from_millis(5),
            chunk_samples: 100,
            ..FakeConfig::default()
        });
        let pool = WorkerPool::start(probe.clone(), PoolConfig::new(1)).unwrap();
        let handle = pool.handle();
        let (tx, rx) = mpsc::channel();
        let blocker = CancellationToken::new();
        handle
            .try_submit(job(&"a".repeat(50), blocker.clone(), tx.clone()))
            .unwrap();
        wait_until("worker busy", || handle.busy_workers() == 1);
        let queued = CancellationToken::new();
        handle
            .try_submit(job("queued", queued.clone(), tx))
            .unwrap();
        queued.cancel();
        blocker.cancel();
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), JobOutcome::Cancelled);
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), JobOutcome::Cancelled);
        // Only the blocker reached the engine.
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unit_engine_pool_panic_workerreplaced_countrestored() {
        let probe = Probe::new(FakeConfig::default());
        let pool = WorkerPool::start(probe, PoolConfig::new(2)).unwrap();
        let handle = pool.handle().clone();
        let (tx, rx) = mpsc::channel();
        handle
            .try_submit(job("kaboom", CancellationToken::new(), tx.clone()))
            .unwrap();
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), JobOutcome::Panicked);
        wait_until("replacement", || {
            handle.restarts_total() == 1 && handle.live_workers() == 2
        });
        assert_eq!(handle.panics_total(), 1);
        for _ in 0..4 {
            handle
                .try_submit(job("after", CancellationToken::new(), tx.clone()))
                .unwrap();
        }
        for _ in 0..4 {
            assert!(matches!(
                rx.recv_timeout(WAIT).unwrap(),
                JobOutcome::Finished(_)
            ));
        }
        assert_eq!(handle.live_workers(), 2);
    }

    #[test]
    fn unit_engine_pool_panicindone_workerreplaced() {
        let pool = WorkerPool::start(Arc::new(FakeEngine::default()), PoolConfig::new(1)).unwrap();
        let handle = pool.handle().clone();
        handle
            .try_submit(Job {
                done: Box::new(|_| panic!("callback panic")),
                ..job("a", CancellationToken::new(), mpsc::channel().0)
            })
            .unwrap();
        wait_until("replacement", || handle.restarts_total() == 1);
        assert_eq!(handle.panics_total(), 1);
        let (tx, rx) = mpsc::channel();
        handle
            .try_submit(job("b", CancellationToken::new(), tx))
            .unwrap();
        assert!(matches!(
            rx.recv_timeout(WAIT).unwrap(),
            JobOutcome::Finished(_)
        ));
    }

    #[test]
    fn unit_engine_pool_onstart_runsbeforeengineandnotforcancelled() {
        let pool = WorkerPool::start(Arc::new(FakeEngine::default()), PoolConfig::new(1)).unwrap();
        let started = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let counter = Arc::clone(&started);
        pool.handle()
            .try_submit(Job {
                on_start: Some(Box::new(move || {
                    counter.fetch_add(1, Ordering::AcqRel);
                })),
                ..job("a", CancellationToken::new(), tx)
            })
            .unwrap();
        assert!(matches!(
            rx.recv_timeout(WAIT).unwrap(),
            JobOutcome::Finished(_)
        ));
        assert_eq!(started.load(Ordering::Acquire), 1);

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let (tx, rx) = mpsc::channel();
        let counter = Arc::clone(&started);
        pool.handle()
            .try_submit(Job {
                on_start: Some(Box::new(move || {
                    counter.fetch_add(1, Ordering::AcqRel);
                })),
                ..job("b", cancelled, tx)
            })
            .unwrap();
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), JobOutcome::Cancelled);
        assert_eq!(started.load(Ordering::Acquire), 1);
    }

    #[test]
    fn unit_engine_pool_engineerror_reportedasfailed() {
        let pool = WorkerPool::start(Arc::new(FakeEngine::default()), PoolConfig::new(1)).unwrap();
        let (tx, rx) = mpsc::channel();
        pool.handle()
            .try_submit(Job {
                voice: VoiceId::new("nope"),
                ..job("a", CancellationToken::new(), tx)
            })
            .unwrap();
        assert_eq!(
            rx.recv_timeout(WAIT).unwrap(),
            JobOutcome::Failed(EngineError::UnknownVoice("nope".to_owned()))
        );
    }

    #[test]
    fn unit_engine_pool_shutdown_dropsqueuedjobsunrun() {
        let probe = Probe::new(FakeConfig {
            chunk_delay: Duration::from_millis(5),
            chunk_samples: 100,
            ..FakeConfig::default()
        });
        let pool = WorkerPool::start(probe.clone(), PoolConfig::new(1)).unwrap();
        let handle = pool.handle().clone();
        let (tx, rx) = mpsc::channel();
        handle
            .try_submit(job(&"a".repeat(10), CancellationToken::new(), tx.clone()))
            .unwrap();
        wait_until("worker busy", || handle.busy_workers() == 1);
        handle
            .try_submit(job("queued", CancellationToken::new(), tx))
            .unwrap();
        pool.shutdown();
        // The running job finished; the queued one was dropped without `done`.
        assert!(matches!(
            rx.recv_timeout(WAIT).unwrap(),
            JobOutcome::Finished(_)
        ));
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unit_engine_pool_config_fromenvvalue_parses() {
        let cores = thread::available_parallelism().map_or(1, NonZeroUsize::get);
        assert_eq!(
            PoolConfig::from_env_value(None).unwrap().workers.get(),
            cores
        );
        assert_eq!(
            PoolConfig::from_env_value(Some("  "))
                .unwrap()
                .workers
                .get(),
            cores
        );
        assert_eq!(PoolConfig::default().workers.get(), cores);
        let four = PoolConfig::from_env_value(Some("4")).unwrap();
        assert_eq!(four.workers.get(), 4);
        assert_eq!(four.queue_capacity.get(), DEFAULT_QUEUE_CAPACITY);
        assert!(four.pin_cores);
        for bad in ["0", "-1", "four"] {
            let err = PoolConfig::from_env_value(Some(bad)).unwrap_err();
            assert_eq!(err, PoolError::InvalidWorkerThreads(bad.to_owned()));
            assert!(err.to_string().contains(WORKER_THREADS_ENV));
        }
        assert_eq!(PoolConfig::new(0).workers.get(), 1);
        assert_eq!(
            PoolConfig::new(1)
                .with_queue_capacity(0)
                .queue_capacity
                .get(),
            1
        );
    }

    #[test]
    fn unit_engine_pool_debug_and_display_hide_text() {
        let (tx, _rx) = mpsc::channel();
        let shown = format!("{:?}", job("secret words", CancellationToken::new(), tx));
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("text_chars: 12"), "{shown}");
        let pool = WorkerPool::start(Arc::new(FakeEngine::default()), PoolConfig::new(1)).unwrap();
        assert!(format!("{:?}", pool.handle()).contains("PoolHandle"));
        assert_eq!(pool.handle().sample_rate(), 24_000);
        assert_eq!(pool.handle().engine().id(), "fake");
        assert_eq!(
            PoolError::QueueFull.to_string(),
            "worker pool queue is full"
        );
        assert_eq!(
            PoolError::ShuttingDown.to_string(),
            "worker pool is shutting down"
        );
        assert_eq!(
            PoolError::Spawn("x".to_owned()).to_string(),
            "cannot spawn worker thread: x"
        );
    }
}
