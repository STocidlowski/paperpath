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
//! When a job's deadline passes, or [`ScanWorker::abandon`] is called, the
//! worker stops waiting: [`ScanWorker::poll`] answers [`ScanError::TimedOut`]
//! (or nothing, for an abandon) and the worker is free for the next job. The
//! job's thread is not waited for; whatever it answers later is discarded.
//!
//! **By default that is all it does**, and the scan itself runs on to its own
//! end on a thread nobody is waiting for. With
//! [`ScanWorker::cancel_scans`] switched on, the job's [`CancelToken`] is
//! cancelled too, which asks the backend to stop
//! ([`ScannerBackend::acquire_cancellable`]). It is off by default because
//! what a driver does with a cancel is the driver's business, and the two
//! measured so far (both over WIA, a long sheet at 600 dpi) disagree:
//!
//! * **Ambir nScan 690gt**: stops. Told at its first progress report, the driver ran the rest of
//!   the sheet out at feed speed and the scanner answered a new request about 4 seconds later.
//! * **Epson ES-400**: does not stop, and may be left unusable. The driver accepted the cancel one
//!   second in and scanned on for the remaining 32 seconds of the sheet, discarding the pages at
//!   the end. After one of two cancelled runs every later scan failed at once with a generic
//!   driver error until the scanner was power-cycled; after the other it scanned normally.
//!
//! So switch it on for scanners you have tried it on. TWAIN and SANE do not
//! act on the token at all yet. And no cancel reaches a driver that has hung.
//!
//! After an abandonment the device may still be busy: a WIA scan started
//! while the old transfer winds down can meet the driver's "busy", and TWAIN's
//! source manager is one per process with its jobs serialised by this crate,
//! so the next TWAIN call, an audit's listing included, queues behind the
//! abandoned one. Give every job after an abandonment a deadline.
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

use crate::{
    capture::{
        self,
        Capture,
        CaptureOptions,
        DeliveredResolution,
    },
};
use crate::backend::{
    AuditProgress,
    AuditedDevice,
    CancelToken,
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
    /// A [`ScanWorker::start_capture`]: the acquisition, prepared.
    Capture(Result<Box<PreparedCapture>, ScanError>),
}

/// What a [`ScanWorker::start_capture`] job answers.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedCapture {
    /// How the resolution delivered compares with the one asked for, read
    /// from the frames before any trim re-encoded them.
    pub delivered: DeliveredResolution,
    /// The pages, prepared.
    pub capture: Capture,
}

/// Which kind of job is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    /// Looking for scanners.
    Audit,
    /// Scanning.
    Acquire,
    /// Scanning, then preparing the pages.
    Capture,
}

/// The job in flight.
struct Running {
    kind: JobKind,
    results: Receiver<Outcome>,
    started: Instant,
    deadline: Option<Duration>,
    /// Cancelled when the job is given up on, for a backend that can stop.
    cancel: CancelToken,
}

/// One background scanning job at a time, polled rather than waited on.
pub struct ScanWorker {
    factory: BackendFactory,
    running: Option<Running>,
    progress: AuditProgress,
    /// Whether giving up on a job also asks its backend to stop.
    cancel_scans: bool,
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
            cancel_scans: false,
        }
    }

    /// Whether a deadline or an [`Self::abandon`] also asks the backend to
    /// stop the scan. Off by default; see the module docs for what the
    /// scanners measured so far do with it before switching it on.
    pub const fn cancel_scans(&mut self, enabled: bool) {
        self.cancel_scans = enabled;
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
        self.spawn(JobKind::Audit, deadline, move |backend, _cancel| {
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
        self.spawn(JobKind::Acquire, deadline, move |backend, cancel| {
            Outcome::Pages(backend.acquire_cancellable(&request, cancel))
        })
    }

    /// Start one acquisition and prepare its pages on the same background
    /// thread ([`capture::prepare`]): the whole way from the scanner to pages
    /// worth showing, without blocking the caller for either half. Returns
    /// whether the job started.
    ///
    /// `deadline` covers the scan and the preparation together. Preparation
    /// is plain computation, a second or so a page when this crate is built
    /// optimized, and it cannot hang; allow for it on a long batch.
    pub fn start_capture(&mut self, request: ScanRequest, options: CaptureOptions, deadline: Option<Duration>) -> bool {
        self.spawn(JobKind::Capture, deadline, move |backend, cancel| {
            Outcome::Capture(backend.acquire_cancellable(&request, cancel).map(|pages| {
                let delivered = capture::delivered_resolution(&pages, request.resolution);
                Box::new(PreparedCapture {
                    delivered,
                    capture: capture::prepare(pages, &options),
                })
            }))
        })
    }

    fn spawn(
        &mut self,
        kind: JobKind,
        deadline: Option<Duration>,
        job: impl FnOnce(&dyn ScannerBackend, &CancelToken) -> Outcome + Send + 'static,
    ) -> bool {
        if self.running.is_some() {
            return false;
        }
        let factory = self.factory;
        let (sender, results) = mpsc::channel();
        let cancel = CancelToken::new();
        let job_cancel = cancel.clone();
        let spawned = thread::Builder::new()
            .name("paperpath-scan".to_owned())
            .spawn(move || {
                // Built here, on the thread that uses it.
                let backend = factory();
                // A send that fails means the job was abandoned and nobody is
                // listening: its result is dropped with it.
                let _ = sender.send(job(backend.as_ref(), &job_cancel));
            });
        match spawned {
            Ok(_detached) => {
                self.running = Some(Running {
                    kind,
                    results,
                    started: Instant::now(),
                    deadline,
                    cancel,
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
                    "worker: a {kind:?} job passed its {}s deadline and is no longer waited for (asked to stop: {})",
                    limit.as_secs(),
                    self.cancel_scans
                );
                if self.cancel_scans {
                    running.cancel.cancel();
                }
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
    /// Whether the scanner itself stops depends on the backend. See the module
    /// docs.
    pub fn abandon(&mut self) -> bool {
        match self.running.take() {
            Some(running) => {
                log::info!(
                    "worker: a {:?} job was abandoned by request (asked to stop: {})",
                    running.kind,
                    self.cancel_scans
                );
                if self.cancel_scans {
                    running.cancel.cancel();
                }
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
        JobKind::Capture => Outcome::Capture(Err(error)),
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

    /// A backend that can stop: its acquisition runs until it is cancelled.
    struct Stoppable;

    /// How many stoppable acquisitions ended because they were cancelled.
    static STOPPED: AtomicUsize = AtomicUsize::new(0);

    impl ScannerBackend for Stoppable {
        fn list_devices(&self) -> Result<Vec<ScannerDevice>, ScanError> {
            Ok(Vec::new())
        }

        fn capabilities(&self, _device: &str) -> Result<ScannerCapabilities, ScanError> {
            Ok(ScannerCapabilities::default())
        }

        fn acquire(&self, request: &ScanRequest) -> Result<Vec<ScannedPage>, ScanError> {
            self.acquire_cancellable(request, &CancelToken::new())
        }

        fn acquire_cancellable(&self, _request: &ScanRequest, cancel: &CancelToken) -> Result<Vec<ScannedPage>, ScanError> {
            let started = Instant::now();
            while !cancel.is_cancelled() && started.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(5));
            }
            if cancel.is_cancelled() {
                STOPPED.fetch_add(1, Ordering::SeqCst);
                return Err(ScanError::Cancelled);
            }
            Ok(Vec::new())
        }
    }

    fn stoppable() -> Box<dyn ScannerBackend + Send + Sync> {
        Box::new(Stoppable)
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
    fn a_capture_job_scans_and_prepares_on_the_workers_thread() {
        let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        ACQUIRE_MS.store(0, Ordering::SeqCst);
        let mut worker = ScanWorker::new(fake);
        // The fake's "page" is not an image, and says it came as asked.
        assert!(worker.start_capture(request("scanner"), CaptureOptions::default(), Some(Duration::from_secs(5))));
        assert_eq!(worker.busy(), Some(JobKind::Capture));
        let Some(Outcome::Capture(Ok(prepared))) = wait(&mut worker) else {
            panic!("the capture arrives");
        };
        assert_eq!(prepared.delivered, DeliveredResolution::AsAsked);
        assert_eq!(prepared.capture.pages.len(), 1, "kept, though it would not decode");
        assert!(!prepared.capture.pages[0].decoded);

        assert!(worker.start_capture(request("empty"), CaptureOptions::default(), None));
        assert_eq!(wait(&mut worker), Some(Outcome::Capture(Err(ScanError::FeederEmpty))));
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
    fn a_deadline_and_an_abandon_tell_a_backend_to_stop_only_when_asked_to() {
        let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let stopped_before = STOPPED.load(Ordering::SeqCst);

        // By default the scan is left to run: the worker only stops waiting.
        let mut passive = ScanWorker::new(stoppable);
        assert!(passive.start_acquire(request("left running"), None));
        assert!(passive.abandon());
        thread::sleep(Duration::from_millis(80));
        assert_eq!(STOPPED.load(Ordering::SeqCst), stopped_before, "nothing was told to stop");

        let mut worker = ScanWorker::new(stoppable);
        worker.cancel_scans(true);

        assert!(worker.start_acquire(request("slow"), Some(Duration::from_millis(40))));
        assert_eq!(
            wait(&mut worker),
            Some(Outcome::Pages(Err(ScanError::TimedOut { seconds: 0 }))),
            "the worker reports the deadline, not the backend's later answer"
        );
        thread::sleep(Duration::from_millis(100));
        assert_eq!(STOPPED.load(Ordering::SeqCst), stopped_before + 1, "the scan itself was stopped");

        assert!(worker.start_acquire(request("given up"), None));
        thread::sleep(Duration::from_millis(20));
        assert!(worker.abandon());
        thread::sleep(Duration::from_millis(100));
        assert_eq!(STOPPED.load(Ordering::SeqCst), stopped_before + 2);
        assert!(worker.poll().is_none());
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
