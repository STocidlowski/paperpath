//! [`ScannerBackend`] driving the SANE command-line tools.
//!
//! Shells out to `scanimage`, which is why this module is compiled off the
//! `wasm32` target entirely. `sane-utils` is a stock Debian/Ubuntu package
//! rather than vendor software: no manufacturer SDK is needed, and any scanner
//! a SANE backend claims is reachable. It is not a binding to `libsane`.
//!
//! ## Why a scratch directory exists at all
//!
//! `scanimage` writes a single image to stdout, and multi-image duplex needs
//! `--batch`, which writes numbered *files* and is documented as incompatible
//! with stdout. Since a duplex pass is the whole point for identity and
//! insurance cards, the batch is written into a **memory-backed** directory
//! (`/dev/shm` where it exists) and removed as soon as the bytes are read, so
//! nothing reaches a spinning disk or an SSD's wear-levelled blocks.
//!
//! Memory-backing is **verified, not assumed** — [`mount_is_memory_backed`]
//! reads the mount table, because "conventionally a tmpfs" is not a good enough
//! answer for the directory a patient's driver's license gets written to. When
//! it cannot be confirmed the capture still runs, but it says so: refusing to
//! scan would be the wrong trade at a front desk, while quietly writing
//! identity documents to a disk is exactly what this module exists to avoid.
//!
//! macOS lands in that fallback by default — it has no `/dev/shm`, and no tmpfs
//! at any well-known path — which is worth knowing before pointing this backend
//! at an Apple workstation.
//!
//! That tmpfs round trip is a property of the *command-line* backend, not of
//! the design: a `saned` or `libsane` client would fill a caller-supplied
//! buffer and need no scratch space at all.
//!
//! ## Deadlines
//!
//! Every child runs under one. [`std::process::Command::output`] waits for
//! ever, so a scanner that stops answering mid-transfer would hold the worker
//! thread — and with it the Scan button — for the rest of the session. The
//! 2026-08-28 jam recovered only because the SANE backend gave up on its own
//! after 67 s: that was the driver relenting, not this code, and a USB
//! transport that simply goes quiet extends no such courtesy.
//!
//! ## Failure text is not personal data
//!
//! `scanimage`'s stderr names devices, options and transport states. It never
//! sees document content, so surfacing it verbatim is safe and is much more
//! useful to a front-desk operator than a generic failure.

use std::{
    fs,
    io::{
        ErrorKind,
        Read,
    },
    path::{
        Path,
        PathBuf,
    },
    process::{
        Child,
        Command,
        Output,
        Stdio,
    },
    sync::mpsc::{
        Receiver,
        RecvTimeoutError,
        channel,
    },
    thread,
    time::{
        Duration,
        Instant,
    },
};

use crate::backend::{
    AUDIT_BUDGET,
    AuditedDevice,
    DeviceListing,
    ScanError,
    ScanRequest,
    ScannedPage,
    ScannerBackend,
    ScannerCapabilities,
    ScannerDevice,
    audit_in_listing_order,
    device_list_format,
    parse_capabilities,
    parse_device_list,
};

/// The SANE command-line frontend this backend drives.
const SCANIMAGE: &str = "scanimage";

/// Image format requested from `scanimage`.
///
/// PNG rather than PNM: it is lossless, roughly a fifth the size on a scanned
/// page, and the `image` crate is already built with its decoder enabled.
const OUTPUT_FORMAT: &str = "png";

/// MIME type matching [`OUTPUT_FORMAT`].
const OUTPUT_CONTENT_TYPE: &str = "image/png";

/// How long a device probe may run before it is abandoned.
///
/// Listing devices and reading options are conversations with the driver, not
/// with the paper transport, so thirty seconds still catches a hung USB
/// enumeration while the operator is plausibly still looking at the window.
///
/// It is not the "well under a second" this comment used to claim. Measured
/// on the LMDE front desk with four devices: the listing took 10.8 s
/// (2026-12-14) and 11.5 s (2026-12-15), a `--help -d DEVICE` probe 8 to 14 s
/// because it listed them all again, and a probe in the [`PROBE_ARGS`] form,
/// which does not, 0.02 to 0.30 s. This bounds one run; [`AUDIT_BUDGET`] bounds
/// all the runs of one search.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// What follows `-d DEVICE` to read a device's options.
///
/// * `-A` (`--all-options`) prints the device's option list and exits. Unlike `--help -d DEVICE` it
///   does not go on to print "List of available devices", which is a second `sane_get_devices` —
///   every driver in `dll.conf` asked again, once **per probed device**. That was most of a 45-60 s
///   audit on the front desk.
/// * `-n` (`--dont-scan`) is there so that a probe can never move paper: a sheet-fed card scanner
///   feeds a card the moment a scan starts. `-A` already exits before the scan in 1.2.1 and 1.4.0
///   (`scanimage.c`), so `-n` is the guarantee for a `scanimage` in which it does not.
const PROBE_ARGS: [&str; 2] = ["-A", "-n"];

/// How long one acquisition may run before it is abandoned.
///
/// Deliberately loose. A fifty-page duplex batch at 300 dpi is minutes of
/// honest work, and killing a real scan is a worse outcome than waiting out a
/// dead one, so this is sized to catch a wedged transport rather than to bound
/// a slow job.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(600);

/// How often a running child is re-checked while waiting on its deadline.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How long an exited child's pipe may stay open *and silent* before its output
/// is taken as complete.
///
/// Normally never waited: the pipe closes with the child and the read ends at
/// once. It only runs out when something else still holds the pipe, and then it
/// is the drain thread's time to take what the child left in it, at most the 64
/// KB a Linux pipe holds. Every byte that arrives starts it again.
const DRAIN_QUIET: Duration = Duration::from_millis(500);

/// The most [`DRAIN_QUIET`] can be stretched to for one pipe, so that a helper
/// that goes on writing to the pipe it inherited cannot hold the worker either.
const DRAIN_LIMIT: Duration = Duration::from_secs(2);

/// How long a killed child is waited for before a thread of its own is left to
/// reap it.
const REAP_GRACE: Duration = Duration::from_secs(2);

/// Linux's mount table.
const PROC_MOUNTS: &str = "/proc/mounts";

/// [`ScannerBackend`] implemented over the `scanimage` executable.
#[derive(Clone, Debug)]
pub struct SaneCliBackend {
    /// Program to invoke. Injectable so a test can point at a stub.
    program: String,
    /// How long one audit goes on starting probes. Injectable for the same
    /// reason.
    audit_budget: Duration,
}

impl Default for SaneCliBackend {
    fn default() -> Self {
        Self::with_program(SCANIMAGE)
    }
}

impl SaneCliBackend {
    /// A backend driving a specific program rather than `scanimage` on `PATH`.
    #[must_use]
    pub fn with_program(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            audit_budget: AUDIT_BUDGET,
        }
    }

    /// Run the backend program under a deadline.
    ///
    /// Maps a missing executable to [`ScanError::BackendMissing`] rather than a
    /// bare I/O error, and kills the child if `timeout` expires.
    ///
    /// Both pipes are drained on their own threads ([`wait_bounded`]).
    /// Waiting on a child while its stderr fills the pipe buffer deadlocks,
    /// and `scanimage` is chatty enough on a long batch to reach that buffer.
    fn run(&self, args: &[&str], timeout: Duration) -> Result<Output, ScanError> {
        // The one place a scanner program is started, so the one place that
        // can prove no unit test starts the real one: two did, through the
        // scanning window's audit, and probed whatever SANE could see on the
        // machine running `cargo test`. A test drives a stub (`with_program`).
        #[cfg(test)]
        assert_ne!(
            self.program, SCANIMAGE,
            "a unit test must not run the real `{SCANIMAGE}`"
        );

        let child = Command::new(&self.program)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                if err.kind() == ErrorKind::NotFound {
                    ScanError::BackendMissing {
                        program: self.program.clone(),
                    }
                } else {
                    ScanError::Io {
                        detail: err.to_string(),
                    }
                }
            })?;

        wait_bounded(child, &self.program, timeout).map_err(|ended| match ended {
            ChildEnded::Unwaitable { detail } => ScanError::Io { detail },
            ChildEnded::TimedOut => ScanError::TimedOut {
                seconds: timeout.as_secs(),
            },
        })
    }
}

/// How a child that gave no [`Output`] ended.
pub(crate) enum ChildEnded {
    /// It could not be waited on.
    Unwaitable {
        /// What the system said.
        detail: String,
    },
    /// Its deadline passed and it was stopped.
    TimedOut,
}

/// Wait for `child`, started from `program` with both its output pipes
/// captured, for at most `timeout`, and kill it then.
///
/// Both pipes are drained on their own threads. Nothing here waits without
/// a limit once the child has exited or been killed: see [`collect`] and
/// [`reap`]. What the child wrote is never logged, only how much.
pub(crate) fn wait_bounded(mut child: Child, program: &str, timeout: Duration) -> Result<Output, ChildEnded> {
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now().checked_add(timeout);

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let (stdout, stdout_ended) = collect(&stdout, DRAIN_QUIET, DRAIN_LIMIT);
                let (stderr, stderr_ended) = collect(&stderr, DRAIN_QUIET, DRAIN_LIMIT);
                if !(stdout_ended && stderr_ended) {
                    // Byte counts only, never what was printed.
                    log::warn!(
                        "scanner: `{program}` exited but something it started still holds its output open; continuing with the {} + {} bytes it wrote",
                        stdout.len(),
                        stderr.len()
                    );
                }
                return Ok(Output { status, stdout, stderr });
            }
            Ok(None) => {}
            Err(err) => {
                if let Err(kill) = child.kill() {
                    log::debug!("scanner: could not stop an unwaitable child: {kill}");
                }
                return Err(ChildEnded::Unwaitable { detail: err.to_string() });
            }
        }

        // An overflowed deadline is treated as already expired: the failure
        // mode of a bad clock should be a stopped scan, never an unbounded
        // wait holding the worker thread.
        if deadline.is_none_or(|at| Instant::now() >= at) {
            // A kill that fails is worth knowing about: it means the
            // deadline did not actually reclaim anything, and the next
            // scan will be competing with a process still holding the
            // device.
            if let Err(err) = child.kill() {
                log::debug!("scanner: could not stop the timed-out child: {err}");
            }
            reap(child, REAP_GRACE);
            // The pipes are deliberately *not* read to their end. Killing
            // a child does not kill its own children, and any orphan that
            // inherited the pipe keeps it open: joining the drains here
            // once took 29 s to return a 300 ms timeout. Returning drops
            // the receivers, which costs a thread until the pipe closes
            // on its own, a far cheaper price than the worker thread.
            log::warn!("scanner: `{program}` exceeded its {}s deadline and was stopped", timeout.as_secs());
            return Err(ChildEnded::TimedOut);
        }

        thread::sleep(POLL_INTERVAL);
    }
}

/// Read one of the child's pipes on its own thread, handing over each piece as
/// it arrives.
///
/// Piece by piece rather than `read_to_end`, because the end may never come: a
/// helper process a SANE driver leaves behind inherits the pipe and holds it
/// open after `scanimage` has exited, and what was read by then has to be
/// reachable without it. The channel disconnects at end-of-file, or when the
/// read fails part way: these bytes are diagnostics, and losing some is not a
/// reason to fail a capture that otherwise succeeded.
///
/// Once nobody is receiving, the thread reads on and throws away. Closing the
/// pipe instead would kill the helper with `SIGPIPE` on its next write, and it
/// may be in the middle of something with the scanner.
fn drain(pipe: Option<impl Read + Send + 'static>) -> Receiver<Vec<u8>> {
    let (sender, receiver) = channel();
    thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            return;
        };
        let mut chunk = vec![0_u8; 16 * 1024];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => return,
                Ok(read) => {
                    // An error means the run is over and has let go.
                    drop(sender.send(chunk.get(..read).unwrap_or_default().to_vec()));
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => {
                    log::debug!("scanner: a backend pipe ended early: {err}");
                    return;
                }
            }
        }
    });
    receiver
}

/// Everything read from an exited child's pipe, and whether the pipe ended.
///
/// Waits for the end, but only while bytes keep coming: after `quiet` without
/// any, or `limit` in all, it returns what there is. There is no portable way
/// to ask whether a pipe somebody else holds open is empty, so `quiet` is what
/// stands in for the question; it is long beside the microseconds a waiting
/// reader needs, and running out of it is logged by the caller.
fn collect(pieces: &Receiver<Vec<u8>>, quiet: Duration, limit: Duration) -> (Vec<u8>, bool) {
    let started = Instant::now();
    let mut collected = Vec::new();
    loop {
        match pieces.recv_timeout(quiet) {
            Ok(piece) => collected.extend_from_slice(&piece),
            Err(RecvTimeoutError::Disconnected) => return (collected, true),
            Err(RecvTimeoutError::Timeout) => return (collected, false),
        }
        if started.elapsed() >= limit {
            return (collected, false);
        }
    }
}

/// Reap a killed child, without letting it hold the caller.
///
/// A kill is only a request. A process stuck inside a USB call in the kernel
/// does not die until that call returns, which for a wedged scanner may be
/// never, and `wait` would then hold the worker thread just as the scan did.
/// After `grace` a thread of its own does the waiting, so the child still does
/// not stay behind as a zombie.
fn reap(mut child: Child, grace: Duration) {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(err) => {
                log::debug!("scanner: could not reap the timed-out child: {err}");
                return;
            }
        }
        if started.elapsed() >= grace {
            break;
        }
        thread::sleep(POLL_INTERVAL);
    }
    log::warn!("scanner: the stopped backend has not exited; it may still hold the scanner");
    thread::spawn(move || {
        if let Err(err) = child.wait() {
            log::debug!("scanner: could not reap the timed-out child: {err}");
        }
    });
}

/// Whether `mount_point` names a memory-backed filesystem in a mount table.
///
/// Pure over the table's text, so it is testable on any host — including the
/// Windows box this project is usually developed on.
///
/// `/proc/mounts` is whitespace-separated: device, mount point, filesystem
/// type. Only `tmpfs` and `ramfs` keep their contents out of persistent
/// storage; `overlay`, `ext4` and friends do not, however temporary the path
/// looks.
///
/// Whitespace in a path is octal-escaped in that table. Nothing here creates a
/// scratch base containing a space, and a missed match costs only a warning, so
/// the escapes are compared as written rather than decoded.
#[must_use]
pub fn mount_is_memory_backed(mounts: &str, mount_point: &str) -> bool {
    mounts.lines().any(|line| {
        // Skip the device column; the mount point and type follow it.
        let mut fields = line.split_whitespace().skip(1);
        let point = fields.next();
        let fstype = fields.next();
        point == Some(mount_point) && matches!(fstype, Some("tmpfs" | "ramfs"))
    })
}

/// Where one batch's pages are written, and whether that place is memory.
struct Scratch {
    /// The directory itself, removed as soon as the batch has been read.
    dir: PathBuf,
    /// Whether its filesystem keeps contents out of persistent storage.
    ///
    /// `false` also covers "could not tell", which is treated identically: an
    /// unverified claim about where a patient's identity document landed is
    /// worth no more than a negative one.
    memory_backed: bool,
}

/// How `scanimage` starts the notice it prints whenever no `--format` was
/// given — which is every probe, healthy or not, `--help` and `-A` alike.
const FORMAT_NOTICE: &str = "Output format is not set";

/// How `scanimage` starts a line of its own, as opposed to a driver's.
const SCANIMAGE_SAYS: &str = "scanimage:";

/// The stderr lines that say something about *this run*.
///
/// Two kinds of line are dropped, both measured on the LMDE front desk
/// 2026-12-14 with `scanimage` 1.2.1:
///
/// * **Driver chatter**, which starts with `[`. Opening a sheet-fed card scanner prints six lines of
///   `[13:19:03.053370] [cardscan] WARNING: Your scanner is not fully supported or at least …` on
///   every run, successful or not.
/// * [`FORMAT_NOTICE`], printed by every probe.
///
/// Both come *before* the line that matters, and reporting the first line of
/// stderr is how a device that would not open was described to the operator
/// as "Output format is not set, using pnm as a default."
fn meaningful_lines(stderr: &str) -> impl Iterator<Item = &str> {
    stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('[') && !line.starts_with(FORMAT_NOTICE))
}

/// The one stderr line worth showing an operator, if there is one.
///
/// A line `scanimage` wrote itself (`scanimage: open of device … failed:
/// Invalid argument`) outranks everything else: a batch also prints `Scanning
/// page 1` and `Batch terminated, 0 pages scanned`, which are true and say
/// nothing about why.
fn failure_line(stderr: &str) -> Option<&str> {
    meaningful_lines(stderr)
        .find(|line| line.starts_with(SCANIMAGE_SAYS))
        .or_else(|| meaningful_lines(stderr).next())
}

/// Whether the run reported a jam.
///
/// Read from [`meaningful_lines`] only, so a driver's banner can never be
/// mistaken for the transport's state.
fn reports_jam(stderr: &str) -> bool {
    meaningful_lines(stderr).any(|line| line.to_ascii_lowercase().contains("jam"))
}

/// Whether the run reported an empty feeder.
fn reports_empty_feeder(stderr: &str) -> bool {
    meaningful_lines(stderr).any(|line| {
        let lowered = line.to_ascii_lowercase();
        lowered.contains("out of documents") || lowered.contains("no documents")
    })
}

/// Turn a failed `scanimage` run into the most actionable error available.
///
/// Ordering matters: a jam also emits the feeder's status, so the jam must be
/// recognised first or it would be reported as an ordinary backend error.
#[must_use]
pub fn classify_failure(stderr: &str, pages_recovered: usize) -> ScanError {
    if reports_jam(stderr) {
        return ScanError::FeederJammed;
    }
    // `scanimage` ends every successful batch by trying one more page and
    // being told the feeder is empty, so this only means "empty" when it
    // produced nothing at all.
    if pages_recovered == 0 && reports_empty_feeder(stderr) {
        return ScanError::FeederEmpty;
    }

    let detail = failure_line(stderr)
        .unwrap_or("the backend exited with an error")
        .to_owned();
    ScanError::Backend { detail }
}

/// A unique, preferably memory-backed directory for one batch.
///
/// Prefers `/dev/shm`, which is a tmpfs on every Linux the front desk runs, so
/// captured pages never touch persistent storage — and confirms that rather
/// than trusting the convention. Falls back to the platform temp directory when
/// it is absent, which is a real disk on both Windows and macOS.
fn scratch_dir() -> Result<Scratch, ScanError> {
    let shm = Path::new("/dev/shm");
    let (base, memory_backed) = if shm.is_dir() {
        // An unreadable mount table is not an error; it means "cannot confirm",
        // which is reported as not memory-backed.
        let mounts = fs::read_to_string(PROC_MOUNTS).unwrap_or_default();
        (shm.to_path_buf(), mount_is_memory_backed(&mounts, "/dev/shm"))
    } else {
        (std::env::temp_dir(), false)
    };

    let dir = base.join(format!("paperpath_scan_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).map_err(|err| ScanError::Io {
        detail: err.to_string(),
    })?;
    Ok(Scratch { dir, memory_backed })
}

/// Read every page the batch produced, ordered by filename.
///
/// `scanimage` numbers batch output sequentially from the format string, so
/// lexical order is capture order: for a duplex pass, front then back.
fn collect_pages(dir: &Path) -> Result<Vec<ScannedPage>, ScanError> {
    let entries = fs::read_dir(dir).map_err(|err| ScanError::Io {
        detail: err.to_string(),
    })?;

    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();

    let mut pages = Vec::with_capacity(files.len());
    for path in files {
        let bytes = fs::read(&path).map_err(|err| ScanError::Io {
            detail: err.to_string(),
        })?;
        if bytes.is_empty() {
            continue;
        }
        pages.push(ScannedPage {
            bytes,
            content_type: OUTPUT_CONTENT_TYPE,
            // `scanimage`'s PNG says it itself, in its `pHYs` chunk, which
            // the worker reads before anything re-encodes the page.
            delivered_dpi: None,
        });
    }
    Ok(pages)
}

/// Remove the scratch directory, logging rather than failing.
///
/// Best-effort by design: the pages are already in memory by this point, and
/// failing an otherwise-successful capture because a tmpfs unlink raced would
/// lose real clinical work over housekeeping.
fn discard_scratch(dir: &Path) {
    if let Err(err) = fs::remove_dir_all(dir) {
        log::warn!("scanner: could not remove scratch directory: {err}");
    }
}

impl ScannerBackend for SaneCliBackend {
    fn list_devices(&self) -> Result<Vec<ScannerDevice>, ScanError> {
        let format = device_list_format();
        let output = self.run(&["-f", &format], PROBE_TIMEOUT)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let DeviceListing {
            devices,
            unexpected_lines,
        } = parse_device_list(&stdout);

        if unexpected_lines > 0 {
            // The count and never the text: it can be a page that a machine
            // on the network served. Ahead of the empty check, because a list
            // that was nothing else is when this matters most.
            log::warn!(
                "scanner: the device list held {unexpected_lines} line(s) of unexpected output, which were ignored"
            );
        }

        if devices.is_empty() {
            // A device-less run exits non-zero on some builds and zero on
            // others; either way "nothing found" is the useful message.
            return Err(ScanError::NoDevices);
        }
        log::info!("scanner: found {} device(s)", devices.len());
        Ok(devices)
    }

    fn capabilities(&self, device: &str) -> Result<ScannerCapabilities, ScanError> {
        let [all_options, dont_scan] = PROBE_ARGS;
        let output = self.run(&["-d", device, all_options, dont_scan], PROBE_TIMEOUT)?;
        if !output.status.success() {
            // Where a device that will not open lands in this form: exit 1,
            // nothing on stdout, the reason on stderr.
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(classify_failure(&stderr, 0));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let caps = parse_capabilities(&stdout);
        if caps.sources.is_empty() && caps.modes.is_empty() && caps.resolutions.is_empty() {
            // Kept from the `--help` probe, which exited 0 even when the
            // device would not open and put the reason on stderr alone. `-A`
            // exits 1 for that in the two versions measured; a `scanimage`
            // that does not must still not read as "reported no scan options".
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ScanError::Backend {
                detail: failure_line(&stderr)
                    .unwrap_or("the device reported no scan options")
                    .to_owned(),
            });
        }
        Ok(caps)
    }

    /// One device after another, on purpose.
    ///
    /// The front desk lists the same Epson ES-400 under two drivers
    /// (`epsonds:libusb:…` and `epsonscan2:…`). Probed together they would
    /// open one USB interface at the same instant, and whichever lost would
    /// be shown as not connected: a working scanner hidden to save the 0.02 to
    /// 0.30 s a probe takes there. So this reports progress instead of racing.
    fn audit_reporting(&self, progress: &dyn Fn(usize, usize)) -> Result<Vec<AuditedDevice>, ScanError> {
        audit_in_listing_order(self, self.audit_budget, progress)
    }

    fn acquire(&self, request: &ScanRequest) -> Result<Vec<ScannedPage>, ScanError> {
        let Scratch { dir, memory_backed } = scratch_dir()?;

        if !memory_backed {
            // Loud, but not fatal: a front desk that cannot scan is a worse
            // outcome than one that scans through a disk. The path is a random
            // directory name, not personal data.
            log::warn!(
                "scanner: scratch directory {} is not confirmed memory-backed; captured pages will touch persistent storage before they are removed",
                dir.display()
            );
        }

        // `--batch` needs a printf-style template; `scanimage` fills the index.
        let template = dir.join("page%03d.png");
        let Some(template) = template.to_str() else {
            discard_scratch(&dir);
            return Err(ScanError::Io {
                detail: "scratch path is not valid UTF-8".to_owned(),
            });
        };

        let resolution = request.resolution.to_string();
        let batch = format!("--batch={template}");
        let format = format!("--format={OUTPUT_FORMAT}");

        // No `-x` / `-y`: constraining the scan window jams rigid cards. The
        // oversized capture is trimmed afterwards by the caller. See
        // `backend.rs` module docs.
        let args = [
            "-d",
            request.device.as_str(),
            "--source",
            request.source.as_str(),
            "--mode",
            request.mode.as_str(),
            "--resolution",
            resolution.as_str(),
            format.as_str(),
            batch.as_str(),
        ];

        let output = match self.run(&args, ACQUIRE_TIMEOUT) {
            Ok(output) => output,
            Err(err) => {
                discard_scratch(&dir);
                return Err(err);
            }
        };

        let pages = match collect_pages(&dir) {
            Ok(pages) => pages,
            Err(err) => {
                discard_scratch(&dir);
                return Err(err);
            }
        };
        discard_scratch(&dir);

        let stderr = String::from_utf8_lossy(&output.stderr);

        // A jam is reported even when a page was recovered: the operator has to
        // clear the transport before anything else happens, and silently
        // returning a partial capture would hide that.
        if reports_jam(&stderr) {
            log::warn!("scanner: transport jammed after {} page(s)", pages.len());
            return Err(ScanError::FeederJammed);
        }

        if pages.is_empty() {
            return Err(classify_failure(&stderr, 0));
        }

        if !output.status.success() {
            log::warn!(
                "scanner: backend exited non-zero but produced {} page(s); keeping them",
                pages.len()
            );
        }

        // Byte counts only — never a page's content or a document title.
        log::info!(
            "scanner: captured {} page(s), {} bytes total",
            pages.len(),
            pages.iter().map(ScannedPage::len).sum::<usize>()
        );
        Ok(pages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::backend::DEVICE_ENTRY_MARKER;

    #[test]
    fn a_jam_outranks_every_other_diagnosis() {
        // Verbatim shape of the 2026-08-28 jam, which also printed the feeder
        // status. Without jam-first ordering this would read as a generic error.
        let stderr = "scanimage: sane_get_parameters: Document feeder jammed\n\
                      Scanned page 1. (scanner status = 6)\n";
        assert_eq!(classify_failure(stderr, 1), ScanError::FeederJammed);
    }

    #[test]
    fn empty_feeder_is_only_empty_when_nothing_was_captured() {
        let stderr = "scanimage: sane_start: Document feeder out of documents\n";
        // Every successful batch ends with this line, so with pages in hand it
        // is normal termination, not a failure.
        assert_eq!(classify_failure(stderr, 0), ScanError::FeederEmpty);
        assert!(matches!(classify_failure(stderr, 2), ScanError::Backend { .. }));
    }

    #[test]
    fn unrecognised_failures_surface_the_first_real_line() {
        let stderr = "\n\n  scanimage: open of device foo failed: Invalid argument\n";
        assert_eq!(
            classify_failure(stderr, 0),
            ScanError::Backend {
                detail: "scanimage: open of device foo failed: Invalid argument".to_owned()
            }
        );
    }

    #[test]
    fn empty_stderr_still_produces_a_usable_message() {
        assert_eq!(
            classify_failure("", 0),
            ScanError::Backend {
                detail: "the backend exited with an error".to_owned()
            }
        );
    }

    /// What opening a sheet-fed card scanner puts on stderr before anything
    /// else, on every run (LMDE 7, 2026-12-14). The first line is the
    /// driver's; the other five were not recorded word for word, so they are
    /// stand-ins of the same shape — a timestamp, the backend's name, text.
    /// Two of them are worded to mention a jam and an empty feeder on
    /// purpose: a banner must never be read as the transport's state.
    const CARD_BANNER: &str = "\
[13:19:03.053370] [cardscan] WARNING: Your scanner is not fully supported or at least
[13:19:03.053401] [cardscan] stand-in banner line two
[13:19:03.053412] [cardscan] stand-in: report a paper jam to the driver's authors
[13:19:03.053423] [cardscan] stand-in: or a feeder that is out of documents
[13:19:03.053434] [cardscan] stand-in banner line five
[13:19:03.053445] [cardscan] stand-in banner line six
";

    /// One duplex sheet on the card scanner: front, back, then the feeder is empty.
    /// `scanimage` exits 0. The progress lines are `scanimage` 1.2.1's own.
    fn card_duplex_sheet() -> String {
        format!(
            "{CARD_BANNER}Scanning infinity pages, incrementing by 1, numbering from 1\n\
             Scanning page 1\n\
             Scanned page 1. (scanner status = 5)\n\
             Scanning page 2\n\
             Scanned page 2. (scanner status = 5)\n\
             Scanning page 3\n\
             scanimage: sane_start: Document feeder out of documents\n\
             Batch terminated, 2 pages scanned\n"
        )
    }

    /// Nothing in the card scanner's feeder: about six seconds, then exit 7.
    fn card_empty_feeder() -> String {
        format!(
            "{CARD_BANNER}Scanning infinity pages, incrementing by 1, numbering from 1\n\
             Scanning page 1\n\
             scanimage: sane_start: Document feeder out of documents\n\
             Batch terminated, 0 pages scanned\n"
        )
    }

    /// A sheet stuck in the card scanner's transport.
    fn card_jam() -> String {
        format!(
            "{CARD_BANNER}Scanning infinity pages, incrementing by 1, numbering from 1\n\
             Scanning page 1\n\
             scanimage: sane_read: Document feeder jammed\n\
             Batch terminated, 0 pages scanned\n"
        )
    }

    #[test]
    fn a_duplex_sheet_behind_the_driver_banner_is_not_a_jam_or_an_empty_feeder() {
        // With both sides in hand the closing "out of documents" is how a
        // batch ends. Were this run ever classified, the line shown must be
        // `scanimage`'s own — not the banner's first line, which is what the
        // first-line rule reported for every failure on that scanner.
        assert_eq!(
            classify_failure(&card_duplex_sheet(), 2),
            ScanError::Backend {
                detail: "scanimage: sane_start: Document feeder out of documents".to_owned()
            }
        );
        assert!(!reports_jam(&card_duplex_sheet()), "the banner's wording is not a jam");
    }

    #[test]
    fn an_empty_feeder_behind_the_driver_banner_is_still_an_empty_feeder() {
        assert_eq!(classify_failure(&card_empty_feeder(), 0), ScanError::FeederEmpty);
    }

    #[test]
    fn a_jam_behind_the_driver_banner_is_still_a_jam() {
        assert_eq!(classify_failure(&card_jam(), 0), ScanError::FeederJammed);
        assert!(reports_jam(&card_jam()));
    }

    #[test]
    fn a_driver_banner_alone_is_neither_a_jam_nor_an_empty_feeder_nor_the_reason() {
        // The banner is printed on every run. Its words must not decide what
        // the operator is told, and it is never the line they are shown.
        assert_eq!(
            classify_failure(CARD_BANNER, 0),
            ScanError::Backend {
                detail: "the backend exited with an error".to_owned()
            }
        );
    }

    #[test]
    fn the_reason_a_device_would_not_open_outranks_the_format_notice() {
        // Verbatim from `scanimage --help -d nosuch:dev` (1.2.1), which exits
        // 0. The notice comes first and was what the operator was shown.
        let stderr = "Output format is not set, using pnm as a default.\n\
                      scanimage: open of device nosuch:dev failed: Invalid argument\n";
        assert_eq!(
            failure_line(stderr),
            Some("scanimage: open of device nosuch:dev failed: Invalid argument")
        );
        // A healthy `--help` prints the notice and nothing else, and that is
        // not a reason for anything.
        assert_eq!(
            failure_line("Output format is not set, using pnm as a default.\n"),
            None
        );
    }

    #[test]
    fn a_line_from_scanimage_outranks_an_earlier_progress_line() {
        let stderr = "Scanning page 1\nscanimage: sane_start: Invalid argument\n";
        assert_eq!(failure_line(stderr), Some("scanimage: sane_start: Invalid argument"));
        // With nothing from `scanimage` itself, the first real line stands.
        assert_eq!(failure_line("[x] chatter\nDevice busy\n"), Some("Device busy"));
    }

    #[test]
    #[should_panic(expected = "a unit test must not run the real `scanimage`")]
    fn the_real_scanimage_is_never_run_from_a_unit_test() {
        // The guard in `run`: it fires before anything is spawned, so this
        // test starts no process either.
        drop(SaneCliBackend::default().list_devices());
    }

    /// A stand-in for `scanimage`, as a shell script in its own directory:
    /// prints `stdout`, writes `pages` files where `--batch=` points, prints
    /// `stderr`, and exits with `code`. Holds no scanner and opens no device.
    #[cfg(unix)]
    struct Stub {
        /// The directory holding the script, removed on drop.
        dir: PathBuf,
        /// The backend driving the script.
        backend: SaneCliBackend,
    }

    #[cfg(unix)]
    impl Stub {
        fn new(stdout: &str, stderr: &str, pages: usize, code: i32) -> Self {
            // The heredoc delimiters are quoted, so nothing in the fixture
            // text is expanded by the shell.
            Self::from_script(&format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$@\" > \"$0.args\"\n\
                 template=\n\
                 for arg in \"$@\"; do\n\
                 case \"$arg\" in --batch=*) template=${{arg#--batch=}} ;; esac\n\
                 done\n\
                 cat <<'STUB_STDOUT'\n{stdout}\nSTUB_STDOUT\n\
                 page=1\n\
                 while [ \"$page\" -le {pages} ]; do\n\
                 printf 'side %s' \"$page\" > \"$(printf \"$template\" \"$page\")\"\n\
                 page=$((page + 1))\n\
                 done\n\
                 cat >&2 <<'STUB_STDERR'\n{stderr}\nSTUB_STDERR\n\
                 exit {code}\n"
            ))
        }

        /// A stand-in that answers the listing (`-f …`) with `listing` and
        /// every other run with `options`, always exiting 0 — enough of
        /// `scanimage` for a whole audit.
        fn answering(listing: &str, options: &str) -> Self {
            Self::from_script(&format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = -f ]; then\n\
                 cat <<'STUB_LISTING'\n{listing}\nSTUB_LISTING\n\
                 else\n\
                 cat <<'STUB_OPTIONS'\n{options}\nSTUB_OPTIONS\n\
                 fi\n"
            ))
        }

        fn from_script(body: &str) -> Self {
            use std::os::unix::fs::PermissionsExt as _;

            let dir = std::env::temp_dir().join(format!("paperpath_scan_stub_{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("stub directory");
            let script = dir.join("scanimage-stub");
            fs::write(&script, body).expect("stub script");
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("stub mode");
            let backend = SaneCliBackend::with_program(script.to_str().expect("a UTF-8 temp path"));
            Self { dir, backend }
        }

        /// The arguments the last run was given, one per element.
        fn last_args(&self) -> Vec<String> {
            fs::read_to_string(self.dir.join("scanimage-stub.args"))
                .expect("the stub records its arguments")
                .lines()
                .map(str::to_owned)
                .collect()
        }

        /// Run `call` against the stub, again if the kernel refused to
        /// execute a file another test's `fork` still held open for writing
        /// (`ETXTBSY`) — a race between threads of one test binary, and
        /// nothing to do with the code under test.
        fn call<T>(&self, call: impl Fn(&SaneCliBackend) -> Result<T, ScanError>) -> Result<T, ScanError> {
            for _ in 0..40 {
                match call(&self.backend) {
                    Err(ScanError::Io { detail }) if detail.contains("busy") => {
                        thread::sleep(Duration::from_millis(50));
                    }
                    outcome => return outcome,
                }
            }
            call(&self.backend)
        }
    }

    #[cfg(unix)]
    impl Drop for Stub {
        fn drop(&mut self) {
            discard_scratch(&self.dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_duplex_sheet_from_the_card_comes_back_as_its_two_sides() {
        // `acquire` end to end over the measured shape: six banner lines,
        // two pages, "out of documents", exit 0.
        let stub = Stub::new("", &card_duplex_sheet(), 2, 0);
        let request = ScanRequest {
            device: "cardscan:libusb:001:007".to_owned(),
            source: "ADF Duplex".to_owned(),
            mode: "Gray".to_owned(),
            resolution: 300,
        };
        let pages = stub.call(|backend| backend.acquire(&request)).expect("two sides");
        let bodies: Vec<&[u8]> = pages.iter().map(|page| page.bytes.as_slice()).collect();
        assert_eq!(bodies, [b"side 1".as_slice(), b"side 2".as_slice()], "front, then back");
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_card_feeder_and_a_jam_are_told_apart_through_acquire() {
        let request = ScanRequest {
            device: "cardscan:libusb:001:007".to_owned(),
            source: "ADF Duplex".to_owned(),
            mode: "Gray".to_owned(),
            resolution: 300,
        };
        let empty = Stub::new("", &card_empty_feeder(), 0, 7);
        assert_eq!(
            empty.call(|backend| backend.acquire(&request)),
            Err(ScanError::FeederEmpty)
        );
        // The exit code of a jam was not recorded; `acquire` does not read it.
        let jam = Stub::new("", &card_jam(), 0, 6);
        assert_eq!(
            jam.call(|backend| backend.acquire(&request)),
            Err(ScanError::FeederJammed)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_probe_lists_the_options_without_the_device_list_and_can_never_scan() {
        // The stub's stdout is the head of `scanimage -d test:0 -A -n`
        // (1.2.1, the SANE `test` backend): a blank line, the header, options.
        let stub = Stub::new(
            "\nAll options specific to device `test:0':\n  Scan Mode:\n    --mode Gray|Color [Gray]\n    \
             --resolution 1..1200dpi (in steps of 1) [0.000762939]\n    --source Flatbed|Automatic Document \
             Feeder [Flatbed]\n",
            "Output format is not set, using pnm as a default.",
            0,
            0,
        );
        let caps = stub.call(|backend| backend.capabilities("test:0")).expect("options");
        assert_eq!(caps.sources, ["Flatbed", "Automatic Document Feeder"]);

        let args = stub.last_args();
        assert_eq!(args, ["-d", "test:0", "-A", "-n"]);
        // Said separately, because each is its own promise. `-n`: a probe
        // never moves paper, and the card scanner feeds a card when a scan starts.
        assert!(args.iter().any(|arg| arg == "-n" || arg == "--dont-scan"), "{args:?}");
        // `--help`: it lists every device again, 8 to 14 s per probe on the
        // front desk.
        assert!(!args.iter().any(|arg| arg == "--help" || arg == "-h"), "{args:?}");
        // And nothing that is a scan: no output format, no batch.
        assert!(
            !args
                .iter()
                .any(|arg| arg.starts_with("--format") || arg.starts_with("--batch")),
            "{args:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_device_that_would_not_open_fails_its_probe_with_the_reason() {
        // Verbatim from `scanimage -d nosuch:dev -A -n` (1.2.1 and 1.4.0):
        // nothing on stdout, these two lines on stderr, exit 1.
        let stub = Stub::new(
            "",
            "Output format is not set, using pnm as a default.\n\
             scanimage: open of device nosuch:dev failed: Invalid argument",
            0,
            1,
        );
        assert_eq!(
            stub.call(|backend| backend.capabilities("nosuch:dev")),
            Err(ScanError::Backend {
                detail: "scanimage: open of device nosuch:dev failed: Invalid argument".to_owned()
            })
        );
    }

    /// `entries` as `scanimage` prints them in the format it is asked for.
    #[cfg(unix)]
    fn listing_of(entries: &[&str]) -> String {
        entries
            .iter()
            .map(|entry| format!("{DEVICE_ENTRY_MARKER}{entry}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[cfg(unix)]
    #[test]
    fn the_listing_asks_for_marked_entries_and_takes_nothing_else() {
        // The parser is only half: were the marker missing from what
        // `scanimage` is asked for, no scanner would ever be found.
        let listing = listing_of(&["cardscan:libusb:001:009|Acme|CardScan 100|sheetfed scanner"]);
        let stub = Stub::new(&format!("<html>\n<p>a|b|c|d</p></html>{listing}"), "", 0, 0);
        let devices = stub.call(ScannerBackend::list_devices).expect("one scanner");
        let names: Vec<&str> = devices.iter().map(|device| device.name.as_str()).collect();
        assert_eq!(names, ["cardscan:libusb:001:009"]);
        assert_eq!(stub.last_args(), ["-f", "@@paperpath-device@@%d|%v|%m|%t%n"]);

        let noise = Stub::new("<html>\n<p>a|b|c|d</p></html>", "", 0, 0);
        assert_eq!(
            noise.call(ScannerBackend::list_devices),
            Err(ScanError::NoDevices),
            "a web page is not a scanner"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_scanimage_audit_out_of_time_lists_the_scanners_and_asks_none() {
        // No time at all is the one budget a test can spend without waiting;
        // what happens part way through is pinned in `backend`.
        let mut stub = Stub::answering(
            &listing_of(&["epsonds:libusb:002:002|Epson|ES-400|ESC/I-2"]),
            "    --source ADF Front|ADF Duplex [ADF Front]",
        );
        assert_eq!(stub.backend.audit_budget, AUDIT_BUDGET, "what a real audit runs under");
        stub.backend.audit_budget = Duration::ZERO;
        let audited = stub
            .call(|backend| backend.audit_reporting(&|probed, _| assert_eq!(probed, 0)))
            .expect("an audit");
        assert_eq!(audited.len(), 1);
        assert!(!audited.iter().any(AuditedDevice::is_connected));
    }

    #[cfg(unix)]
    #[test]
    fn a_scanimage_audit_says_how_far_it_has_got() {
        // Two of the front desk's four listing lines, and one option list for
        // both. The worker calls `audit_reporting`; without this backend's
        // override it would report nothing.
        let stub = Stub::answering(
            &listing_of(&[
                "epsonds:libusb:002:002|Epson|ES-400|ESC/I-2",
                "cardscan:libusb:001:007|Acme|CardScan 100|sheetfed scanner",
            ]),
            "\nAll options specific to device `x':\n    --mode Color|Gray [Gray]\n    --source ADF Front|ADF \
             Back|ADF Duplex [ADF Front]\n    --resolution 600|300|200|100dpi [100]",
        );
        let seen = std::cell::RefCell::new(Vec::new());
        let audited = stub
            .call(|backend| {
                seen.borrow_mut().clear();
                backend.audit_reporting(&|probed, listed| seen.borrow_mut().push((probed, listed)))
            })
            .expect("an audit");
        assert_eq!(*seen.borrow(), [(0, 2), (1, 2), (2, 2)]);
        let names: Vec<&str> = audited.iter().map(|entry| entry.device.name.as_str()).collect();
        assert_eq!(names, ["epsonds:libusb:002:002", "cardscan:libusb:001:007"]);
        assert!(audited.iter().all(AuditedDevice::is_connected));
    }

    #[cfg(unix)]
    #[test]
    fn a_device_that_would_not_open_says_why_although_help_exited_zero() {
        // The `--help -d DEVICE` shape of a device that will not open: the
        // generic help on stdout, exit 0, and the reason on stderr only. The
        // probe no longer runs `--help` (2026-12-14), and `-A` exits 1 for
        // this; the branch stays for a `scanimage` that exits 0 regardless.
        let stub = Stub::new(
            "Usage: scanimage [OPTION]...\n\nList of available devices:\n    test:0 test:1",
            "Output format is not set, using pnm as a default.\n\
             scanimage: open of device nosuch:dev failed: Invalid argument",
            0,
            0,
        );
        assert_eq!(
            stub.call(|backend| backend.capabilities("nosuch:dev")),
            Err(ScanError::Backend {
                detail: "scanimage: open of device nosuch:dev failed: Invalid argument".to_owned()
            })
        );

        // A device that opened and simply advertises none of the three
        // options keeps the old sentence: the notice is not a reason.
        let silent = Stub::new(
            "Usage: scanimage [OPTION]...",
            "Output format is not set, using pnm as a default.",
            0,
            0,
        );
        assert_eq!(
            silent.call(|backend| backend.capabilities("test:0")),
            Err(ScanError::Backend {
                detail: "the device reported no scan options".to_owned()
            })
        );
    }

    #[test]
    fn a_missing_backend_is_reported_as_missing_not_as_io() {
        let backend = SaneCliBackend::with_program("paperpath_no_such_scanner_program");
        assert!(matches!(backend.list_devices(), Err(ScanError::BackendMissing { .. })));
    }

    #[test]
    fn scratch_directories_are_unique_and_removable() {
        let Ok(first) = scratch_dir() else {
            // No writable scratch location; nothing to assert on this host.
            return;
        };
        let Ok(second) = scratch_dir() else {
            discard_scratch(&first.dir);
            return;
        };
        assert_ne!(first.dir, second.dir);
        assert!(first.dir.is_dir());
        discard_scratch(&first.dir);
        discard_scratch(&second.dir);
        assert!(!first.dir.exists());
    }

    #[test]
    fn a_tmpfs_mount_point_is_recognised_as_memory() {
        // Trimmed from a real Linux Mint mount table. The `/dev/shm` line is
        // the one that decides whether a scanned license touches a disk.
        let mounts = "\
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
/dev/nvme0n1p2 / ext4 rw,relatime,errors=remount-ro 0 0
tmpfs /dev/shm tmpfs rw,nosuid,nodev,inode64 0 0
tmpfs /run tmpfs rw,nosuid,nodev,size=1608072k,mode=755 0 0
";
        assert!(mount_is_memory_backed(mounts, "/dev/shm"));
        assert!(mount_is_memory_backed(mounts, "/run"));
        assert!(!mount_is_memory_backed(mounts, "/"), "ext4 is a disk");
        assert!(
            !mount_is_memory_backed(mounts, "/dev/shm/nope"),
            "an unlisted mount point is not memory-backed"
        );
    }

    #[test]
    fn an_unreadable_mount_table_is_not_taken_as_confirmation() {
        // The dangerous failure is the optimistic one: no table must never read
        // as "yes, that is RAM".
        assert!(!mount_is_memory_backed("", "/dev/shm"));
        assert!(!mount_is_memory_backed("garbage", "/dev/shm"));
        // A device column that happens to match must not be mistaken for the
        // mount point column.
        assert!(!mount_is_memory_backed("/dev/shm /mnt ext4 rw 0 0", "/dev/shm"));
    }

    #[test]
    fn pages_come_back_in_capture_order_with_empty_files_skipped() {
        let Ok(scratch) = scratch_dir() else {
            return;
        };
        // `scanimage` numbers batch output from the template, so lexical order
        // is capture order — front then back for a duplex sheet. Written out of
        // order here so that a sort which silently did nothing would fail.
        // The zero-byte page is the one `scanimage` leaves behind when the
        // feeder runs out mid-batch.
        for (name, body) in [
            ("page003.png", b"three".as_slice()),
            ("page001.png", b"one".as_slice()),
            ("page002.png", b"".as_slice()),
        ] {
            fs::write(scratch.dir.join(name), body).expect("scratch write");
        }

        let pages = collect_pages(&scratch.dir).unwrap_or_default();
        discard_scratch(&scratch.dir);

        let bodies: Vec<&[u8]> = pages.iter().map(|page| page.bytes.as_slice()).collect();
        assert_eq!(
            bodies,
            vec![b"one".as_slice(), b"three".as_slice()],
            "capture order, with the empty page dropped"
        );
    }

    #[test]
    fn a_wedged_backend_is_abandoned_at_its_deadline() {
        // The guarantee the deadline adds: a scanner that stops answering must
        // not hold the worker thread — and the Scan button — for the rest of
        // the session.
        #[cfg(windows)]
        let (program, args) = ("cmd", ["/c", "ping -n 30 127.0.0.1 >nul"]);
        #[cfg(not(windows))]
        let (program, args) = ("sh", ["-c", "sleep 30"]);

        let backend = SaneCliBackend::with_program(program);
        let started = Instant::now();
        let outcome = backend.run(&args, Duration::from_millis(300));
        let waited = started.elapsed();

        assert!(
            matches!(outcome, Err(ScanError::TimedOut { .. })),
            "expected a timeout, got {outcome:?}"
        );
        assert!(
            waited < Duration::from_secs(10),
            "waited {waited:?}; the deadline did not fire"
        );
    }

    /// How long a run whose helper holds the pipes may take before a test
    /// calls it unbounded. The helpers below sleep 30 s; the rest is slack for
    /// a loaded machine.
    #[cfg(unix)]
    const HELD_PIPE_BOUND: Duration = Duration::from_secs(10);

    #[cfg(unix)]
    #[test]
    fn a_helper_that_outlives_scanimage_does_not_hold_the_worker() {
        // `scanimage` can exit and leave a driver's helper holding both its
        // pipes, and then end-of-file never comes; the 30 s deadline covered
        // the child only. Protection, not a case seen: the ten-minute search
        // first put down to this was a web page in the device list.
        let stub = Stub::from_script(
            "#!/bin/sh\n\
             sleep 30 &\n\
             echo 'cardscan:libusb:001:007|Acme|CardScan 100|sheetfed scanner'\n\
             echo 'epsonds:libusb:002:002|Epson|ES-400|ESC/I-2'\n\
             echo 'scanimage: the last thing it said' >&2\n\
             exit 0\n",
        );
        let started = Instant::now();
        let output = stub
            .call(|backend| backend.run(&["-f", &device_list_format()], PROBE_TIMEOUT))
            .expect("a child that exited is not a failure");
        let waited = started.elapsed();
        assert!(waited < HELD_PIPE_BOUND, "waited {waited:?} for a pipe nobody closes");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "cardscan:libusb:001:007|Acme|CardScan 100|sheetfed scanner\n\
             epsonds:libusb:002:002|Epson|ES-400|ESC/I-2\n",
            "everything the child printed before it exited"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "scanimage: the last thing it said\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn output_larger_than_the_pipe_arrives_complete_on_both_streams() {
        // Over the 64 KB a Linux pipe holds, so the last of it is still in
        // the pipe when the child exits: once with a helper left holding the
        // pipes, once without.
        const LINES: usize = 20_000;
        let mut expected = (1..=LINES)
            .map(|line| format!("{line:09}"))
            .collect::<Vec<_>>()
            .join("\n");
        expected.push('\n');
        for helper in ["sleep 30 &", ":"] {
            let stub = Stub::from_script(&format!(
                "#!/bin/sh\n{helper}\nseq -f '%09.0f' 1 {LINES}\nseq -f '%09.0f' 1 {LINES} >&2\n"
            ));
            let started = Instant::now();
            let output = stub
                .call(|backend| backend.run(&[], PROBE_TIMEOUT))
                .expect("the child exited");
            let waited = started.elapsed();
            assert!(waited < HELD_PIPE_BOUND, "`{helper}`: waited {waited:?}");
            // Not `assert_eq!`, which would print 200 KB twice.
            assert!(
                output.stdout == expected.as_bytes(),
                "`{helper}`: {} bytes of stdout, expected {}",
                output.stdout.len(),
                expected.len()
            );
            assert!(
                output.stderr == expected.as_bytes(),
                "`{helper}`: {} bytes of stderr, expected {}",
                output.stderr.len(),
                expected.len()
            );
        }
    }

    #[test]
    fn a_pipe_that_never_goes_quiet_is_let_go_at_the_limit() {
        // A helper that goes on logging into the pipe restarts the quiet wait
        // with every line; only the limit ends that.
        let (sender, pieces) = channel();
        thread::spawn(move || {
            while sender.send(b"x".to_vec()).is_ok() {
                thread::sleep(Duration::from_millis(5));
            }
        });
        let started = Instant::now();
        let (collected, ended) = collect(&pieces, Duration::from_secs(5), Duration::from_millis(200));
        assert!(!ended, "the pipe is still open");
        assert_ne!(collected, Vec::<u8>::new(), "what came in the meantime is kept");
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_will_not_die_does_not_hold_the_worker() {
        // Stands in for one stuck in the kernel, which no test can make: it
        // was never killed, so waiting for it takes its whole 5 s.
        let child = Command::new("sleep").arg("5").spawn().expect("sleep starts");
        let started = Instant::now();
        reap(child, Duration::from_millis(100));
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    }

    #[test]
    fn a_prompt_backend_is_not_mistaken_for_a_wedged_one() {
        // The other half of the deadline's contract: a program that finishes
        // must have its output returned, not be killed by an eager poll loop.
        #[cfg(windows)]
        let (program, args) = ("cmd", ["/c", "echo scanned"]);
        #[cfg(not(windows))]
        let (program, args) = ("sh", ["-c", "echo scanned"]);

        let backend = SaneCliBackend::with_program(program);
        let Ok(output) = backend.run(&args, Duration::from_secs(30)) else {
            panic!("a trivial command should have completed");
        };
        assert!(output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("scanned"),
            "stdout was not captured"
        );
    }
}
