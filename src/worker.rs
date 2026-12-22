//! Scan without blocking, and without waiting for ever.
//!
//! Every [`ScannerBackend`] call blocks for as long as the hardware takes, so
//! an application with a user interface runs them on another thread and polls
//! for the answer. [`ScanWorker`] is that thread, and one more thing a
//! blocking call cannot be: **bounded**. A driver that stops answering
//! mid-transfer never returns, and a worker waiting on it would report "busy"
//! until the application restarts.
//!
//! ```no_run
//! use std::time::Duration;
//! use paperpath::{ScanRequest, worker::{Outcome, ScanWorker}};
//!
//! let mut worker = ScanWorker::with_default_backend();
//! worker.start_audit(None);
//! // ... each frame, or on a timer:
//! if let Some(Outcome::Audit(Ok(devices))) = worker.poll() {
//!     if let Some(first) = devices.iter().find(|device| device.is_connected()) {
//!         let request = ScanRequest {
//!             device: first.device.name.clone(),
//!             source: "ADF Duplex".to_owned(),
//!             mode: "Gray".to_owned(),
//!             resolution: 300,
//!         };
//!         worker.start_acquire(request, Some(Duration::from_secs(300)));
//!     }
//! }
//! ```
//!
//! ## What a deadline does, and does not do
//!
//! When a job's deadline passes, or [`ScanWorker::abandon`] is called,
//! [`ScanWorker::poll`] answers [`ScanError::TimedOut`] (or nothing, for an
//! abandon) and the worker is free for the next job at once. The thread that
//! was running the job is **left behind, not stopped**: this crate does not
//! yet cancel a driver call in progress. (WIA has `IWiaTransfer::Cancel` and
//! SANE's child process could be killed early; neither is wired to a deadline
//! here, because neither has been tried on hardware.) If the abandoned call
//! ever returns, its result is discarded.
//!
//! So the application is unblocked, but the device may not be:
//!
//! * **WIA**: the abandoned transfer still holds the device, and a new scan on the same scanner
//!   usually fails with the driver's "busy" until it lets go or the scanner is power-cycled.
//! * **TWAIN**: the source manager is one per process and this crate serialises its jobs, so the
//!   next TWAIN call, an audit's listing included, queues behind the abandoned one. Give every job
//!   after an abandonment a deadline: with one it times out too, and without one it waits for as
//!   long as the abandoned call does.
//! * **SANE**: the `scanimage` child already has its own ten-minute limit and is killed when it
//!   expires; a shorter deadline here abandons the wait, and the child lives until that limit.
//!
//! One job runs at a time. The backend is built on the worker's thread for
//! each job, which is what WIA's per-thread COM apartment needs.

use std::{
    sync::mpsc::{
        self,
        Receiver,
        TryRecvError,
    },
    thread,
    time::{
        Duration,
        Instant,
    },
};

use crate::backend::{
    AuditProgress,
    AuditedDevice,
    ScanError,
    ScanRequest,
    ScannedPage,
    ScannerBackend,
};

/// Builds the backend a job runs against, on the job's own thread. A plain
/// function pointer, so it crosses threads without sharing anything and a
/// test can swap in a fake.
pub type BackendFactory = fn() -> Box<dyn ScannerBackend + Send + Sync>;

/// What a finished job answered.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// A [`ScanWorker::start_audit`]: every listed device with what it
    /// answered. `Err` only when the listing itself failed.
    Audit(Result<Vec<AuditedDevice>, ScanError>),
    /// A [`ScanWorker::start_acquire`]: the pages, or why there are none.
    /// [`ScanError::TimedOut`] when the deadline passed first.
    Pages(Result<Vec<ScannedPage>, ScanError>),
}

/// Which kind of job is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    /// Looking for scanners.
    Audit,
    /// Scanning.
    Acquire,
}

/// The job in flight.
struct Running {
    kind: JobKind,
    results: Receiver<Outcome>,
    started: Instant,
    deadline: Option<Duration>,
}

/// One background scanning job at a time, polled rather than waited on.
pub struct ScanWorker {
    factory: BackendFactory,
    running: Option<Running>,
    progress: AuditProgress,
}

impl std::fmt::Debug for ScanWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanWorker")
            .field("busy", &self.busy())
            .finish_non_exhaustive()
    }
}

impl ScanWorker {
    /// A worker that builds its backend with `factory`.
    #[must_use]
    pub fn new(factory: BackendFactory) -> Self {
        Self {
            factory,
            running: None,
            progress: AuditProgress::default(),
        }
    }

    /// A worker on this platform's [`crate::default_backend`].
    #[must_use]
    pub fn with_default_backend() -> Self {
        Self::new(crate::default_backend)
    }

    /// The kind of job in flight, if there is one. A job whose deadline has
    /// passed still counts until [`Self::poll`] has reported it.
    #[must_use]
    pub fn busy(&self) -> Option<JobKind> {
        self.running.as_ref().map(|running| running.kind)
    }

    /// Whether a job is in flight.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.running.is_some()
    }

    /// How far the running audit has got: `(probed, listed)`, `(0, 0)` until
    /// the device listing has landed. Meaningful for backends that report it
    /// ([`ScannerBackend::audit_reporting`]); the rest stay at `(0, 0)`.
    #[must_use]
    pub fn audit_progress(&self) -> (usize, usize) {
        self.progress.snapshot()
    }

    /// Start looking for scanners. Returns whether the job started: `false`
    /// when one is already running or the thread could not be created.
    ///
    /// `deadline` bounds the whole audit. `None` relies on the backend's own
    /// bounds ([`crate::backend::AUDIT_DEADLINE`],
    /// [`crate::backend::AUDIT_BUDGET`]), which cover a slow probe but not a
    /// listing stuck behind an abandoned job; prefer a deadline.
    pub fn start_audit(&mut self, deadline: Option<Duration>) -> bool {
        // A fresh counter for each audit: an abandoned audit's thread still
        // holds the old one and may go on writing to it.
        self.progress = AuditProgress::default();
        let progress = self.progress.clone();
        self.spawn(JobKind::Audit, deadline, move |backend| {
            Outcome::Audit(backend.audit_reporting(&|probed, listed| progress.record(probed, listed)))
        })
    }

    /// Start one acquisition. Returns whether the job started: `false` when
    /// one is already running or the thread could not be created.
    ///
    /// `deadline` is how long to wait for the pages. Size it for the largest
    /// batch worth waiting for, not for one page: a fifty-page duplex batch
    /// at 300 dpi is minutes of honest work. `None` waits for as long as the
    /// driver takes.
    pub fn start_acquire(&mut self, request: ScanRequest, deadline: Option<Duration>) -> bool {
        self.spawn(JobKind::Acquire, deadline, move |backend| {
            Outcome::Pages(backend.acquire(&request))
        })
    }

    fn spawn(
        &mut self,
        kind: JobKind,
        deadline: Option<Duration>,
        job: impl FnOnce(&dyn ScannerBackend) -> Outcome + Send + 'static,
    ) -> bool {
        if self.running.is_some() {
            return false;
        }
        let factory = self.factory;
        let (sender, results) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("paperpath-scan".to_owned())
            .spawn(move || {
                // Built here, on the thread that uses it.
                let backend = factory();
                // A send that fails means the job was abandoned and nobody is
                // listening: its result is dropped with it.
                let _ = sender.send(job(backend.as_ref()));
            });
        match spawned {
            Ok(_detached) => {
                self.running = Some(Running {
                    kind,
                    results,
                    started: Instant::now(),
                    deadline,
                });
                true
            }
            Err(error) => {
                log::warn!("worker: could not start a scanning thread: {error}");
                false
            }
        }
    }

    /// Collect the running job's answer, if it has one yet. Never blocks.
    ///
    /// Returns [`None`] while the job is still running and when there is no
    /// job. A job whose deadline has passed answers
    /// [`ScanError::TimedOut`] once and is abandoned (see the module docs for
    /// what that leaves behind).
    pub fn poll(&mut self) -> Option<Outcome> {
        let running = self.running.as_ref()?;
        match running.results.try_recv() {
            Ok(outcome) => {
                self.running = None;
                Some(outcome)
            }
            Err(TryRecvError::Disconnected) => {
                // The thread ended without answering: it panicked.
                let kind = running.kind;
                self.running = None;
                let error = ScanError::Io {
                    detail: "the scanning thread stopped without an answer".to_owned(),
                };
                Some(failed(kind, error))
            }
            Err(TryRecvError::Empty) => {
                let limit = running.deadline?;
                if running.started.elapsed() < limit {
                    return None;
                }
                let kind = running.kind;
                log::warn!(
                    "worker: a {kind:?} job passed its {}s deadline and was abandoned; its thread is left to finish",
                    limit.as_secs()
                );
                self.running = None;
                Some(failed(
                    kind,
                    ScanError::TimedOut {
                        seconds: limit.as_secs(),
                    },
                ))
            }
        }
    }

    /// Give up on the running job without waiting for its deadline: the
    /// person scanning pressed Cancel. The worker is free at once and
    /// [`Self::poll`] will answer nothing for the job. Returns whether there
    /// was a job to give up on.
    ///
    /// This does not stop the scanner. See the module docs.
    pub fn abandon(&mut self) -> bool {
        match self.running.take() {
            Some(running) => {
                log::info!("worker: a {:?} job was abandoned by request", running.kind);
                true
            }
            None => false,
        }
    }
}

/// The failed outcome of a job of `kind`.
const fn failed(kind: JobKind, error: ScanError) -> Outcome {
    match kind {
        JobKind::Audit => Outcome::Audit(Err(error)),
        JobKind::Acquire => Outcome::Pages(Err(error)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{
        AtomicU64,
        AtomicUsize,
        Ordering,
    };

    use super::*;
    use crate::backend::{
        ScannerCapabilities,
        ScannerDevice,
    };

    /// How long the fake's `acquire` sleeps, in milliseconds.
    static ACQUIRE_MS: AtomicU64 = AtomicU64::new(0);
    /// How many acquisitions the fake has finished.
    static FINISHED: AtomicUsize = AtomicUsize::new(0);
    /// Tests share the statics above, so they take turns.
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct Fake;

    impl ScannerBackend for Fake {
        fn list_devices(&self) -> Result<Vec<ScannerDevice>, ScanError> {
            Ok(vec![ScannerDevice {
                name: "fake:0".to_owned(),
                ..ScannerDevice::default()
            }])
        }

        fn capabilities(&self, _device: &str) -> Result<ScannerCapabilities, ScanError> {
            Ok(ScannerCapabilities::default())
        }

        fn acquire(&self, request: &ScanRequest) -> Result<Vec<ScannedPage>, ScanError> {
            thread::sleep(Duration::from_millis(ACQUIRE_MS.load(Ordering::SeqCst)));
            FINISHED.fetch_add(1, Ordering::SeqCst);
            if request.device == "empty" {
                return Err(ScanError::FeederEmpty);
            }
            Ok(vec![ScannedPage {
                bytes: request.device.clone().into_bytes(),
                content_type: "image/png",
                delivered_dpi: Some(request.resolution),
            }])
        }
    }

    fn fake() -> Box<dyn ScannerBackend + Send + Sync> {
        Box::new(Fake)
    }

    fn panicking() -> Box<dyn ScannerBackend + Send + Sync> {
        panic!("a backend that cannot be built");
    }

    fn request(device: &str) -> ScanRequest {
        ScanRequest {
            device: device.to_owned(),
            source: "ADF".to_owned(),
            mode: "Gray".to_owned(),
            resolution: 300,
        }
    }

    /// Poll until the job answers, for at most two seconds.
    fn wait(worker: &mut ScanWorker) -> Option<Outcome> {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(2) {
            if let Some(outcome) = worker.poll() {
                return Some(outcome);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn a_job_runs_off_the_calling_thread_and_is_collected_by_polling() {
        let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        ACQUIRE_MS.store(30, Ordering::SeqCst);
        let mut worker = ScanWorker::new(fake);
        assert!(worker.poll().is_none() && !worker.is_busy(), "idle");

        assert!(worker.start_acquire(request("scanner"), None));
        assert_eq!(worker.busy(), Some(JobKind::Acquire));
        assert!(!worker.start_acquire(request("another"), None), "one job at a time");
        assert!(!worker.start_audit(None));

        let Some(Outcome::Pages(Ok(pages))) = wait(&mut worker) else {
            panic!("the pages arrive");
        };
        assert_eq!(pages[0].bytes, b"scanner");
        assert!(!worker.is_busy() && worker.poll().is_none(), "answered once");
    }

    #[test]
    fn a_backends_own_error_comes_through_unchanged() {
        let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        ACQUIRE_MS.store(0, Ordering::SeqCst);
        let mut worker = ScanWorker::new(fake);
        assert!(worker.start_acquire(request("empty"), Some(Duration::from_secs(5))));
        assert_eq!(wait(&mut worker), Some(Outcome::Pages(Err(ScanError::FeederEmpty))));
    }

    #[test]
    fn an_audit_lists_and_probes() {
        let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut worker = ScanWorker::new(fake);
        assert!(worker.start_audit(Some(Duration::from_secs(5))));
        assert_eq!(worker.busy(), Some(JobKind::Audit));
        let Some(Outcome::Audit(Ok(devices))) = wait(&mut worker) else {
            panic!("the audit answers");
        };
        assert_eq!(devices.len(), 1);
        assert!(devices[0].is_connected());
    }

    #[test]
    fn a_job_past_its_deadline_times_out_once_and_frees_the_worker() {
        let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // The "driver" takes 400 ms; the application will wait 50.
        ACQUIRE_MS.store(400, Ordering::SeqCst);
        let finished_before = FINISHED.load(Ordering::SeqCst);
        let mut worker = ScanWorker::new(fake);
        assert!(worker.start_acquire(request("hung"), Some(Duration::from_millis(50))));
        assert_eq!(
            wait(&mut worker),
            Some(Outcome::Pages(Err(ScanError::TimedOut { seconds: 0 })))
        );
        assert!(!worker.is_busy(), "free for the next job at once");
        assert_eq!(FINISHED.load(Ordering::SeqCst), finished_before, "the hung job is still running");

        // The next job runs on its own thread and its answer is its own: the
        // abandoned job's late result is never delivered in its place.
        ACQUIRE_MS.store(0, Ordering::SeqCst);
        assert!(worker.start_acquire(request("next"), Some(Duration::from_secs(5))));
        let Some(Outcome::Pages(Ok(pages))) = wait(&mut worker) else {
            panic!("the next job answers");
        };
        assert_eq!(pages[0].bytes, b"next");

        // Let the abandoned thread finish; nothing more arrives.
        thread::sleep(Duration::from_millis(450));
        assert!(worker.poll().is_none());
    }

    #[test]
    fn abandoning_frees_the_worker_and_answers_nothing() {
        let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        ACQUIRE_MS.store(200, Ordering::SeqCst);
        let mut worker = ScanWorker::new(fake);
        assert!(!worker.abandon(), "nothing to give up on");
        assert!(worker.start_acquire(request("given up"), None));
        assert!(worker.abandon());
        assert!(!worker.is_busy() && worker.poll().is_none());
        thread::sleep(Duration::from_millis(250));
        assert!(worker.poll().is_none(), "the late result is dropped");
        ACQUIRE_MS.store(0, Ordering::SeqCst);
    }

    #[test]
    fn a_thread_that_dies_is_an_error_and_not_a_worker_busy_for_ever() {
        let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut worker = ScanWorker::new(panicking);
        assert!(worker.start_acquire(request("any"), None));
        let Some(Outcome::Pages(Err(ScanError::Io { detail }))) = wait(&mut worker) else {
            panic!("a dead thread is reported");
        };
        assert!(detail.contains("without an answer"), "{detail}");
        assert!(!worker.is_busy());
    }
}
