//! Platform-neutral scanner types and the [`ScannerBackend`] seam.
//!
//! Nothing in this file talks to hardware. It holds the vocabulary every
//! backend shares — devices, capabilities, a scan request, a captured page —
//! plus the pure parsers for the `scanimage` command-line surface, which are
//! the part most worth testing and the part least worth re-deriving in each
//! backend.
//!
//! ## Why a trait at all
//!
//! Each platform has its own way to reach a scanner and none of them is shaped
//! like the others: [`crate::sane`] shells out to `scanimage`, [`crate::wia`]
//! speaks COM, [`crate::twain`] calls into a driver DLL. An application binds
//! to [`ScannerBackend`] and does not have to know which one it was given. A
//! backend nobody has written yet (a pure-Rust `saned` client, eSCL over HTTP)
//! is one more implementation of the same trait.
//!
//! ## The scan-area omission is deliberate
//!
//! [`ScanRequest`] carries no scan-area geometry, and it must not grow any.
//! Constraining SANE's `-y` below the length of the media **jams rigid cards**:
//! a CR80 card is about 86 mm long, and a request truncated to 100 mm stopped
//! the transport with a driver's license still in the path. The same card fed
//! cleanly at 600 dpi with the scan length left at its default. Oversized
//! captures should be trimmed after the fact, never by narrowing the scan window.
//!
//! ## A resolution belongs to the transfer item, not to the device
//!
//! [`ScannerCapabilities::resolutions`] is the list the *chosen source* will
//! accept, and the two backends have to work to make that true because neither
//! platform hands it over that way:
//!
//! * **WIA** exposes a device property store and a per-item one, and they disagree. An Epson
//!   ES-500W advertises 75/100/150/200/300/400/600 dpi at the device and accepts **100 and 300** on
//!   the ADF item a scan is actually configured against. [`crate::wia`] reads the item.
//! * **SANE** re-emits its option surface with the constraints in force for the *currently
//!   selected* source, and [`crate::sane`] asks without naming one — so its list is the default
//!   source's.
//!
//! One list per device is still a simplification: a flatbed and a feeder are
//! different transfer items and may accept different values. It is the shape
//! kept on purpose, because the WIA acquisition path drives one item whatever
//! source is named, so a per-source map would describe items no scan reaches.
//! Both bring-up devices' items agree today (a Brother `MFC-L2820DW` says
//! 100/200/300 on its flatbed *and* its feeder), which is evidence and not a
//! guarantee.
//!
//! Nothing offers a value the list does not carry, and nothing *fails* on one
//! either: a settings blob written before this rule, or a profile carried to a
//! second scanner, is snapped onto the nearest supported value by
//! [`ScannerCapabilities::snap_resolution`] and the operator is told. An
//! **empty** list means "the backend did not say", never "this scanner accepts
//! nothing" — every helper here treats it as unknown and falls back.
//!
//! ## Bitonal capture is reported and never offered
//!
//! [`ScannerCapabilities::modes`] keeps reporting exactly what the device
//! advertises, black-and-white included — a capability list that lies about
//! the hardware is no use to anyone. What is filtered is where a mode is
//! *offered for capture*: [`ScannerCapabilities::capture_modes`] drops every
//! bitonal name, and a stored one is moved by
//! [`ScannerCapabilities::snap_capture_mode`] exactly as an unsupported
//! resolution is moved by [`ScannerCapabilities::snap_resolution`].
//!
//! **The measurement, so nobody re-adds it for the file size.** On an Epson
//! ES-500W over the practice's own redacted corpus (2026-09-09), capturing as
//! `Lineart` was **24x smaller on the wire and 39 % faster** — and it *lost
//! roughly half the numeric digit runs on two of four test pages* (7 of 14,
//! and 14 of 23). Thresholding the gray capture's own pixels client-side lost
//! exactly the same digits, so it is the one-bit quantisation and not the
//! scan. Ink coverage does not predict which pages suffer, so there is no
//! gate to compute; the loss is irreversible at capture, invisible to the
//! operator because the page still looks legible, and the server composes the
//! filed PDF from what is uploaded — so it damages the permanent record and
//! not merely the OCR. Twenty-four times smaller is not worth half the digits
//! on a lab report.
//!
//! ## Liveness is a question, not a list
//!
//! [`ScannerBackend::list_devices`] is cheap and dishonest: it reads an
//! enumerator's property storage and never opens a device, so on Windows it
//! happily returns stale WSD registrations for hardware that left the building
//! months ago (ten entries on the development machine, one of them real).
//! [`ScannerBackend::capabilities`] opens the device, and is therefore the only
//! test of whether a scanner is *there*. [`AuditedDevice`] pairs the two, and
//! `super::audit_devices` is what runs the pair over every listed device —
//! 1.16 s for ten of them, measured 2026-09-08.

use std::{
    sync::{
        Arc,
        atomic::{
            AtomicUsize,
            Ordering,
        },
        mpsc::{
            self,
            RecvTimeoutError,
        },
    },
    thread,
    time::{
        Duration,
        Instant,
    },
};

use serde::{
    Deserialize,
    Serialize,
};
use thiserror::Error;

pub use crate::image_ops::Background;

/// A scanner the backend can address.
///
/// [`Self::name`] is the backend's addressing string — for the `scanimage`
/// backend a SANE device name such as `epsonds:libusb:001:002` — and is the
/// only field that is safe to pass back to the backend. The rest is display.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannerDevice {
    /// Backend-specific device address, passed verbatim to later calls.
    pub name: String,
    /// Manufacturer as the backend reports it (e.g. `Epson`).
    pub vendor: String,
    /// Model as the backend reports it (e.g. `ES-500W`).
    pub model: String,
    /// Backend's device-type string (e.g. `ESC/I-2`). Free text, not a code.
    pub kind: String,
}

impl ScannerDevice {
    /// Vendor and model for display, falling back to the raw device address
    /// when the backend reported neither. Never fabricates a name.
    #[must_use]
    pub fn display_label(&self) -> String {
        let vendor = self.vendor.trim();
        let model = self.model.trim();
        match (vendor.is_empty(), model.is_empty()) {
            (false, false) => format!("{vendor} {model}"),
            (false, true) => vendor.to_owned(),
            (true, false) => model.to_owned(),
            (true, true) => self.name.clone(),
        }
    }
}

/// What one device can actually be asked to do.
///
/// Every field is whatever the device reported. The module never offers an
/// option the hardware did not advertise.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannerCapabilities {
    /// Paper sources, e.g. `ADF Front`, `ADF Duplex`, `Flatbed`.
    pub sources: Vec<String>,
    /// Color modes, e.g. `Lineart`, `Gray`, `Color`.
    pub modes: Vec<String>,
    /// Resolutions in dots per inch the device will accept, ascending.
    ///
    /// **What the transfer path accepts, not what the device advertises** —
    /// see the module docs. Empty means the backend did not report a set, not
    /// that the scanner refuses everything; [`Self::offers_resolution`] and
    /// [`Self::snap_resolution`] both read it that way.
    pub resolutions: Vec<u32>,
}

/// The value in `supported` nearest `wanted`, ties rounding **up**.
///
/// [`None`] only when `supported` is empty, which means the backend did not
/// say what the device accepts — the caller keeps what it had rather than
/// inventing a value or offering none.
///
/// Ties round up because a page can be downsampled afterwards and cannot be
/// sharpened: given 100 and 300 for a wanted 200, 300 is the recoverable
/// mistake. The one rule, shared by seeding
/// by
/// [`ScannerCapabilities::preferred_resolution`] and by
/// [`ScannerCapabilities::snap_resolution`], so a profile cannot be seeded to
/// one value and then snapped to another.
#[must_use]
pub fn nearest_supported_resolution(wanted: u32, supported: &[u32]) -> Option<u32> {
    supported
        .iter()
        .min_by_key(|dpi| (dpi.abs_diff(wanted), std::cmp::Reverse(**dpi)))
        .copied()
}

/// A resolution that was asked for and a supported one used in its place.
///
/// Exists so the substitution is *reported*, never silent: an operator who
/// configured 200 dpi and gets a 300 dpi page has to be told, or the settings
/// page and the scan disagree with nobody noticing. Rendered through
/// [`std::fmt::Display`] — a `{:?}` of this in clinical UI would be the
/// house-rule violation the wording exists to avoid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolutionSnap {
    /// What the profile named — a value this scanner does not offer.
    pub requested: u32,
    /// What will be used instead: the nearest value it does offer.
    pub used: u32,
}

impl std::fmt::Display for ResolutionSnap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "This scanner does not offer {} dpi, so {} dpi is used instead.",
            self.requested, self.used
        )
    }
}

/// Whether a backend color-mode name is the grayscale one.
///
/// Matched on the whole name rather than a substring, so a mode that merely
/// mentions gray is not mistaken for grayscale. Lives here beside
/// [`is_bitonal_mode`] because [`ScannerCapabilities::snap_capture_mode`]
/// needs both, and a second copy elsewhere is how the two would
/// drift apart.
#[must_use]
pub fn is_gray_mode(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    ["gray", "grey", "grayscale", "greyscale"].contains(&lowered.as_str())
}

/// Whether a backend color-mode name is the full-color one.
///
/// Whole-name `Color`, case-insensitive — the same test
/// [`ScannerCapabilities::preferred_capture_mode`] applies, kept in one place so
/// "the device offers color" and "this profile captures in color" cannot
/// disagree about a name. Not widened to eSCL's `RGB24`: that is the open
/// item in `profiles.rs`'s review, and widening it means widening all three.
#[must_use]
pub const fn is_color_mode(name: &str) -> bool {
    name.eq_ignore_ascii_case("color")
}

/// What the scanner named `device` shows where there is no document.
///
/// Decided by the device and never read off a page. A white-backed page
/// printed dark to its edges (an ultrasound print, a photograph) and a card
/// on a black backing can be the same pixels, and trimming is destructive:
/// guessing wrong cuts a page down to whatever is light on it.
///
/// `black_backed_prefixes` is the caller's own list of device-name prefixes
/// known to have a black backing — for SANE, a backend name with its colon,
/// such as `"mybackend:"`. To add one: scan a blank sheet on it and see that
/// the frame around the sheet is black. Everything else is [`Background::Light`].
#[must_use]
pub fn backing_of(device: &str, black_backed_prefixes: &[&str]) -> Background {
    if black_backed_prefixes.iter().any(|prefix| device.starts_with(prefix)) {
        Background::Dark
    } else {
        Background::Light
    }
}

/// Whether a backend color-mode name describes a **bitonal** capture — one
/// bit per pixel, every pixel forced to black or white.
///
/// This is the predicate the whole no-lineart rule hangs off, so it matches
/// the names rather than one backend's spelling: SANE and the WIA shim say
/// `Lineart` and `Halftone`, eSCL devices say `BlackAndWhite1`. Halftone is
/// included deliberately — it is dithered rather than thresholded, but it is
/// still one bit per pixel and destroys the same detail.
///
/// Why any of them are refused for a clinical capture is in this file's
/// module docs, with the measurement. Do not narrow this to `"lineart"`
/// alone: an eSCL backend would then walk straight past it.
#[must_use]
pub fn is_bitonal_mode(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    ["lineart", "line art", "bitonal", "halftone", "black"]
        .iter()
        .any(|needle| lowered.contains(needle))
}

/// A color mode that was stored and a capture mode used in its place.
///
/// The sibling of [`ResolutionSnap`], and deliberately the same shape: a
/// value the profile names, a value that will actually be used, and a
/// [`std::fmt::Display`] sentence saying so. A capture that silently differs
/// from the settings page is how an operator stops trusting either — and here
/// the difference is the whole point, because the stored value is one that
/// throws content away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeSnap {
    /// What the profile named — a bitonal mode, which is never captured with.
    pub requested: String,
    /// What will be used instead.
    pub used: String,
}

impl std::fmt::Display for ModeSnap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Black-and-white ({}) capture discards content needed to read the page, \
             so {} is used instead.",
            self.requested, self.used
        )
    }
}

/// Whether a backend's source name describes a both-sides-in-one-pass source.
///
/// Case-insensitive substring match because the string is the backend's own
/// free text (`sane-epsonds` says `ADF Duplex`), not a coded value.
fn is_duplex_name(source: &str) -> bool {
    source.to_ascii_lowercase().contains("duplex")
}

/// Whether a source name describes a sheet feeder rather than a flatbed.
///
/// Two spellings cover every backend measured so far: SANE and the WIA shim
/// say `ADF`, eSCL devices say `Feeder`. A name matching neither is not
/// assumed to be a flatbed — it simply loses the preference.
fn looks_like_feeder(source: &str) -> bool {
    let lowered = source.to_ascii_lowercase();
    lowered.contains("adf") || lowered.contains("feeder")
}

impl ScannerCapabilities {
    /// The device's duplex source, if it has one.
    ///
    /// Matched case-insensitively on the word "duplex" because the string is
    /// the backend's own free text (`sane-epsonds` says `ADF Duplex`), not a
    /// coded value.
    #[must_use]
    pub fn duplex_source(&self) -> Option<&str> {
        self.sources
            .iter()
            .find(|source| is_duplex_name(source))
            .map(String::as_str)
    }

    /// The device's simplex source — one pass, one side — if it has one.
    ///
    /// Preference order, and each step is a measured front-desk case rather
    /// than a tidy rule:
    ///
    /// 1. A non-duplex source whose name looks like a feeder (`ADF Front`). An operator asking for
    ///    a single-sided scan of a stack means the stack in the feeder, not one sheet on the glass.
    /// 2. Any other non-duplex source — a flatbed, typically.
    /// 3. The first source the device listed at all, which on a device whose only source is a
    ///    duplex one is that duplex source. Scanning both sides of a single-sided page wastes a
    ///    page, where refusing to scan wastes the operator's morning.
    ///
    /// Matched on the backend's own free text, like [`Self::duplex_source`]:
    /// these strings are names, not coded values.
    #[must_use]
    pub fn simplex_source(&self) -> Option<&str> {
        let single_sided = || self.sources.iter().filter(|source| !is_duplex_name(source));
        single_sided()
            .find(|source| looks_like_feeder(source))
            .or_else(|| single_sided().next())
            .or_else(|| self.sources.first())
            .map(String::as_str)
    }

    /// Whether one pass can capture both sides.
    #[must_use]
    pub fn supports_duplex(&self) -> bool {
        self.duplex_source().is_some()
    }

    /// The color modes this device advertises that are **offered for
    /// capture** — every advertised mode except the bitonal ones.
    ///
    /// [`Self::modes`] stays honest about the hardware; this is the list a
    /// picker draws and a profile is seeded from. See the module docs for the
    /// measurement behind the exclusion.
    ///
    /// An **empty** [`Self::modes`] yields an empty list, which means "the
    /// backend did not say" exactly as it does for resolutions — not "this
    /// scanner offers nothing". Callers reading it that way have to say so:
    /// [`Self::only_offers_bitonal`] is `false` for an unknown surface, and
    /// the settings picker leaves a stored value alone rather than blanking
    /// it.
    #[must_use]
    pub fn capture_modes(&self) -> Vec<&str> {
        self.modes
            .iter()
            .map(String::as_str)
            .filter(|mode| !is_bitonal_mode(mode))
            .collect()
    }

    /// Whether the device advertised a bitonal mode that
    /// [`Self::capture_modes`] therefore leaves out.
    ///
    /// The settings page reads it to say *why* the color picker is shorter
    /// than the scanner's own list, rather than leaving the operator to
    /// wonder where black-and-white went.
    #[must_use]
    pub fn advertises_bitonal_mode(&self) -> bool {
        self.modes.iter().any(|mode| is_bitonal_mode(mode))
    }

    /// Whether this device advertised modes and **every one of them** is
    /// bitonal — a scanner that cannot capture a clinical document at all.
    ///
    /// `false` for an empty [`Self::modes`]: silence is the backend not
    /// saying, and refusing a scanner because nothing described it would take
    /// a working device away from the front desk.
    #[must_use]
    pub fn only_offers_bitonal(&self) -> bool {
        !self.modes.is_empty() && self.capture_modes().is_empty()
    }

    /// The device's grayscale capture mode, if it has one.
    #[must_use]
    pub fn gray_capture_mode(&self) -> Option<&str> {
        self.capture_modes().into_iter().find(|mode| is_gray_mode(mode))
    }

    /// The device's full-color capture mode, if it has one.
    ///
    /// Unlike [`Self::preferred_capture_mode`] this never falls back to
    /// another mode: the scanning window's "Scan in colour" checkbox asks
    /// whether the device can capture in color *at all*, and a gray-only
    /// scanner has to answer no rather than offer its gray mode as color.
    #[must_use]
    pub fn color_capture_mode(&self) -> Option<&str> {
        self.capture_modes().into_iter().find(|mode| is_color_mode(mode))
    }

    /// Color if the device offers it, else whatever capture mode it listed
    /// first.
    ///
    /// Color is the safe default for a clinical capture: an insurance card's
    /// payer branding and a license's photograph both carry information that
    /// grayscale discards, and the operator can still step down for bulk text.
    ///
    /// Bitonal modes are not candidates — see [`Self::capture_modes`] — so a
    /// device offering only those answers [`None`] rather than seeding a
    /// profile with a capture that throws content away.
    #[must_use]
    pub fn preferred_capture_mode(&self) -> Option<&str> {
        let offered = self.capture_modes();
        offered
            .iter()
            .find(|mode| is_color_mode(mode))
            .or_else(|| offered.first())
            .copied()
    }

    /// How to move `wanted` onto a color mode this module will capture with,
    /// or [`None`] when it needs no moving.
    ///
    /// The exact counterpart of [`Self::snap_resolution`], and it exists for
    /// the same reason: a settings blob written before the rule, or a profile
    /// carried from a scanner where the operator had chosen `Lineart`. Gray is
    /// the replacement wherever the device has one — the smallest change from
    /// a black-and-white capture that still keeps the page readable — and
    /// color only when it does not.
    ///
    /// [`None`] when `wanted` is already a capture mode, **and also** when the
    /// device offers nothing to move it to. The second case is a scanner that
    /// can only produce bitonal pages, which is refused for capture outright
    /// rather than quietly rewritten; see [`Self::only_offers_bitonal`].
    #[must_use]
    pub fn snap_capture_mode(&self, wanted: &str) -> Option<ModeSnap> {
        if !is_bitonal_mode(wanted) {
            return None;
        }
        let used = self.gray_capture_mode().or_else(|| self.preferred_capture_mode())?;
        Some(ModeSnap {
            requested: wanted.to_owned(),
            used: used.to_owned(),
        })
    }

    /// 300 dpi if available, else the closest supported resolution.
    ///
    /// 300 is the measured sweet spot on the `sane-epsonds` transport: it feeds
    /// rigid cards in about a third of the time 600 dpi takes, and — contrary
    /// to intuition — it is also the resolution from which a license's PDF417
    /// actually decodes, once the page has been upscaled 2x.
    /// Capturing at 600 dpi natively resolves lamination and security-print
    /// texture that defeats the barcode binarizer.
    #[must_use]
    pub fn preferred_resolution(&self) -> Option<u32> {
        const TARGET: u32 = 300;
        nearest_supported_resolution(TARGET, &self.resolutions)
    }

    /// Whether this device offers `dpi`.
    ///
    /// **An empty list answers `true`.** Empty means the backend did not
    /// report a set, not that the scanner refuses everything, and treating
    /// silence as refusal would leave an operator with no resolution at all.
    #[must_use]
    pub fn offers_resolution(&self, dpi: u32) -> bool {
        self.resolutions.is_empty() || self.resolutions.contains(&dpi)
    }

    /// How to move `wanted` onto a resolution this device accepts, or [`None`]
    /// when it needs no moving.
    ///
    /// The answer to a settings blob written before this scanner was on the
    /// desk, and to a profile carried from one scanner to another: an ES-500W
    /// refuses 200 dpi outright (`The parameter is incorrect`), and it refuses
    /// it *after* the operator has loaded the paper. Snapping here means the
    /// driver never sees the impossible value, and returning a
    /// [`ResolutionSnap`] rather than silently rewriting means the operator is
    /// told which value was actually used.
    #[must_use]
    pub fn snap_resolution(&self, wanted: u32) -> Option<ResolutionSnap> {
        if self.offers_resolution(wanted) {
            return None;
        }
        let used = nearest_supported_resolution(wanted, &self.resolutions)?;
        (used != wanted).then_some(ResolutionSnap {
            requested: wanted,
            used,
        })
    }
}

/// A device the last audit listed, and what it answered.
///
/// **"Connected" here means the device answered a capabilities read**, which
/// is the only honest test available. A backend's device list is an
/// enumerator's property storage, not a conversation with hardware: on
/// Windows most WIA entries are stale WSD registrations for printers and
/// scanners that are not on this machine today, so a device *existing* in the
/// list proves nothing at all. Opening it and asking what it can do is what
/// separates the scanner on the desk from the nine that are not — measured at
/// 1.16 s for ten devices, which is why the audit runs on the window opening
/// rather than on a button.
///
/// A device that did not answer is kept in the audit rather than dropped, so
/// the caller can count what it could not reach; only the ones that answered
/// belong in a picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditedDevice {
    /// The device as the backend listed it.
    pub device: ScannerDevice,
    /// What it reported when opened, or `None` when the read failed.
    ///
    /// The failure itself is deliberately not carried: every offline device
    /// fails for the same uninteresting reason (it is not there), and a
    /// per-device error string would only invite putting nine of them in
    /// front of an operator.
    pub capabilities: Option<ScannerCapabilities>,
}

impl AuditedDevice {
    /// Whether the device answered the capabilities read.
    ///
    /// The one liveness test the module has — see the type's docs for why
    /// presence in a device list is not one.
    #[must_use]
    pub const fn is_connected(&self) -> bool {
        self.capabilities.is_some()
    }
}

/// One acquisition, described in the device's own vocabulary.
///
/// Deliberately carries no scan-area geometry — see the module docs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanRequest {
    /// [`ScannerDevice::name`] of the device to drive.
    pub device: String,
    /// One of [`ScannerCapabilities::sources`].
    pub source: String,
    /// One of [`ScannerCapabilities::modes`].
    pub mode: String,
    /// One of [`ScannerCapabilities::resolutions`].
    pub resolution: u32,
}

/// One captured side, held in memory.
///
/// Never derives `Serialize`: a captured page is potentially a patient's
/// identity document, and persisting it into the egui layout state — which is
/// written to disk on every shutdown — would put personal data somewhere nobody expects
/// to find it.
#[derive(Clone, PartialEq, Eq)]
pub struct ScannedPage {
    /// Encoded image bytes, as produced by the backend.
    pub bytes: Vec<u8>,
    /// MIME type of [`Self::bytes`].
    pub content_type: &'static str,
    /// The resolution the backend says this page was delivered at, when it
    /// says one (WIA's readback). `None` leaves the page's own header to
    /// answer — see `delivered_dpi` in the parent module.
    pub delivered_dpi: Option<u32>,
}


// Written by hand so that `{:?}` can never print a scanned page: only how much
// of one there is.
impl std::fmt::Debug for ScannedPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScannedPage")
            .field("bytes", &format_args!("<{} bytes>", self.bytes.len()))
            .field("content_type", &self.content_type)
            .field("delivered_dpi", &self.delivered_dpi)
            .finish()
    }
}

impl ScannedPage {
    /// Size of the encoded page, for display and for the eventual upload cap.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether the backend handed back an empty page.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// A request to stop an acquisition in progress.
///
/// Cloned freely; every clone is the same request. Hand one to
/// [`ScannerBackend::acquire_cancellable`] and call [`Self::cancel`] from any
/// thread. What cancelling achieves depends on the backend: WIA asks the
/// driver to stop the transfer and the scan ends with
/// [`ScanError::Cancelled`]; a backend that cannot stop ignores it.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<std::sync::atomic::AtomicBool>);

impl CancelToken {
    /// A token nobody has cancelled.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the acquisition holding this token to stop.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether [`Self::cancel`] has been called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Why an acquisition could not be completed.
///
/// Variants exist per *operator-actionable* cause: a jam, an empty feeder and a
/// missing backend need three different things done about them, so they are not
/// collapsed into one string.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ScanError {
    /// No scanning backend is available on this build or platform.
    ///
    /// Deliberately does not name a backend: which one is missing depends on
    /// the platform, and a Windows operator told to install SANE would be sent
    /// after the wrong thing entirely.
    #[error("Scanning is not available on this platform or in this build.")]
    Unsupported,

    /// The backend program is not installed or not on `PATH`.
    #[error("`{program}` was not found. Install the SANE command-line tools (`sane-utils`).")]
    BackendMissing {
        /// Program that could not be launched.
        program: String,
    },

    /// The backend ran but reported no scanners.
    #[error("No scanners were found. Check that the scanner is connected and powered on.")]
    NoDevices,

    /// The feeder was empty when the scan started.
    #[error("The document feeder is empty. Load the pages and try again.")]
    FeederEmpty,

    /// The transport jammed.
    #[error("The document feeder jammed. Clear the feeder before scanning again.")]
    FeederJammed,

    /// The acquisition was stopped because its [`CancelToken`] was cancelled.
    /// Pages already delivered by that acquisition are not returned.
    #[error("The scan was cancelled.")]
    Cancelled,

    /// The scanner is known to the system but is not answering: asleep,
    /// switched off, unplugged, or off the network.
    ///
    /// Its own variant because the operator can fix it and nothing is wrong
    /// with the scanner or the driver.
    #[error("That scanner is offline. Check that it is powered on and connected, then try again.")]
    Offline,

    /// The backend exited non-zero for some other reason.
    #[error("The scanner reported an error: {detail}")]
    Backend {
        /// Backend diagnostic text. Device and option names only — a backend
        /// never sees document content, so this cannot carry personal data.
        detail: String,
    },

    /// The backend was still running when its deadline expired.
    ///
    /// Distinct from [`Self::Backend`] because the operator's next move is
    /// different: nothing was reported wrong, the scanner simply stopped
    /// answering, and power-cycling it is usually what clears that.
    #[error(
        "The scanner did not respond within {seconds} seconds, so the attempt was stopped. Check that it is connected and not jammed, then try again."
    )]
    TimedOut {
        /// The deadline that expired, in seconds.
        seconds: u64,
    },

    /// A document's pages arrived at a resolution other than the one asked
    /// for, and the caller decided it could not use them.
    ///
    /// No backend returns this. It is here for the application: pages carry
    /// [`ScannedPage::delivered_dpi`], and a caller that sizes its output from
    /// the requested resolution can refuse a mismatch with one shared error.
    #[error("The scanner delivered these pages at {delivered} where {requested} dpi was asked for. {advice}")]
    DeliveredResolution {
        /// The resolution the request asked for.
        requested: u32,
        /// What arrived, in words: one resolution, or "different resolutions".
        delivered: String,
        /// What the application wants done about it, as a sentence: only it
        /// knows why the mismatch matters and where its settings are.
        advice: String,
    },

    /// The backend could not be launched or its output could not be read.
    #[error("Could not run the scanner backend: {detail}")]
    Io {
        /// Operating-system error text.
        detail: String,
    },
}

/// A source of scanned pages.
///
/// Implementations block for as long as the hardware takes — six seconds for a
/// duplex page at 300 dpi, twenty-two at 600 — so every call must be made off
/// the UI thread. The caller owns that threading; backends stay
/// synchronous and simple.
pub trait ScannerBackend {
    /// Every scanner this backend can see.
    ///
    /// # Errors
    /// [`ScanError::BackendMissing`] when the backend cannot be launched,
    /// [`ScanError::NoDevices`] when it runs but finds nothing.
    fn list_devices(&self) -> Result<Vec<ScannerDevice>, ScanError>;

    /// What `device` can be asked to do.
    ///
    /// # Errors
    /// [`ScanError::Backend`] when the device cannot be interrogated.
    fn capabilities(&self, device: &str) -> Result<ScannerCapabilities, ScanError>;

    /// Run one acquisition, returning every side the pass produced.
    ///
    /// A duplex request yields two pages per sheet, front first.
    ///
    /// # Errors
    /// [`ScanError::FeederEmpty`] when nothing was loaded,
    /// [`ScanError::FeederJammed`] when the transport stalled, or
    /// [`ScanError::Backend`] for any other backend-reported failure.
    fn acquire(&self, request: &ScanRequest) -> Result<Vec<ScannedPage>, ScanError>;

    /// [`Self::acquire`], stoppable through `cancel`.
    ///
    /// The default ignores the token and runs to the end: a backend overrides
    /// this only when it can really stop. One that does answers
    /// [`ScanError::Cancelled`].
    ///
    /// # Errors
    /// As [`Self::acquire`], plus [`ScanError::Cancelled`].
    fn acquire_cancellable(&self, request: &ScanRequest, cancel: &CancelToken) -> Result<Vec<ScannedPage>, ScanError> {
        let _ = cancel;
        self.acquire(request)
    }

    /// List every device and ask each what it can do — the "Find scanners"
    /// pass.
    ///
    /// The default is sequential and stops starting probes after
    /// [`AUDIT_BUDGET`], which is right for a backend whose per-device probe
    /// is already bounded (the `scanimage` backend runs every child under its
    /// own timeout). A backend whose probe can block for minutes on a device
    /// that is registered but gone — WIA does, see [`audit_in_parallel`] —
    /// must override this.
    ///
    /// Every probe's duration is logged, and every failed probe with its
    /// reason ([`audit_in_sequence`]); an override keeps its own logging.
    ///
    /// # Errors
    /// Whatever [`Self::list_devices`] returns; a device that cannot be
    /// interrogated is reported as not connected, never as an error.
    fn audit(&self) -> Result<Vec<AuditedDevice>, ScanError> {
        audit_in_listing_order(self, AUDIT_BUDGET, &|_, _| {})
    }

    /// [`Self::audit`], telling `progress` how far it has got: devices probed
    /// so far, then devices listed.
    ///
    /// What the worker calls. The default ignores `progress`, which is right
    /// for an audit that is over in seconds (WIA's is bounded at
    /// [`AUDIT_DEADLINE`]) and keeps an overridden [`Self::audit`] in charge.
    /// The `scanimage` backend overrides this one instead: its listing alone
    /// took 10.8 s on the front desk, and a window that only says "Looking…"
    /// for that long reads as stuck.
    ///
    /// # Errors
    /// As [`Self::audit`].
    fn audit_reporting(&self, _progress: &dyn Fn(usize, usize)) -> Result<Vec<AuditedDevice>, ScanError> {
        self.audit()
    }
}

/// How long a sequential audit goes on starting probes, its listing included.
///
/// Each `scanimage` run has its own timeout, but their sum had no bound: on
/// the LMDE front desk a polluted listing (see [`parse_device_list`]) became
/// about a hundred "devices" at some 10 s each, and "Looking for scanners…"
/// had not ended after ten minutes.
///
/// Measured there 2026-12-15: 11.5 s for the listing and 0.02 to 0.30 s per
/// probe. A minute leaves room for that and for one wedged device running into
/// its 30 s timeout, with the scanners listed after it still asked. It must
/// stay well above the listing's own timeout, or a slow listing that succeeded
/// would leave no time to ask anyone and every refresh would end the same way.
///
/// A probe already running is not interrupted, so an audit can take this long
/// plus one probe's timeout.
pub const AUDIT_BUDGET: Duration = Duration::from_secs(60);

/// List the devices, then probe each in listing order — the sequential audit.
///
/// No probe is started once `budget` is spent, counted from before the
/// listing. The devices left over are kept as not having answered, like one
/// whose probe failed, so the scanners that did answer are still offered and a
/// refresh asks again.
///
/// The body of [`ScannerBackend::audit`]'s default, and of the `scanimage`
/// backend's [`ScannerBackend::audit_reporting`]. `progress` is told
/// `(probed, listed)`: once when the listing lands, with nothing probed, and
/// again after every probe, answered or not.
///
/// # Errors
/// Whatever [`ScannerBackend::list_devices`] returns.
pub fn audit_in_listing_order<B>(
    backend: &B,
    budget: Duration,
    progress: &dyn Fn(usize, usize),
) -> Result<Vec<AuditedDevice>, ScanError>
where
    B: ScannerBackend + ?Sized,
{
    let started = Instant::now();
    audit_on_clock(backend, budget, &|| started.elapsed(), progress)
}

/// [`audit_in_listing_order`] with the time since it started read from
/// `elapsed`, so a test can spend the budget without waiting for it.
fn audit_on_clock<B>(
    backend: &B,
    budget: Duration,
    elapsed: &dyn Fn() -> Duration,
    progress: &dyn Fn(usize, usize),
) -> Result<Vec<AuditedDevice>, ScanError>
where
    B: ScannerBackend + ?Sized,
{
    let devices = backend.list_devices()?;
    // The listing is a probe of its own on SANE: every backend in
    // `dll.conf` is asked, and four devices took 10.8 s on the front desk.
    log::info!(
        "scanner: listed {} device(s) in {} ms",
        devices.len(),
        elapsed().as_millis()
    );
    let listed = devices.len();
    progress(0, listed);
    let mut probed: usize = 0;
    let audited = audit_in_sequence(
        devices,
        || elapsed() < budget,
        |name| backend.capabilities(name),
        |device, elapsed, failure| {
            log_probe(device, elapsed, failure);
            probed = probed.saturating_add(1);
            progress(probed, listed);
        },
    );
    let unasked = listed.saturating_sub(probed);
    if unasked > 0 {
        log::warn!(
            "scanner: the search used up its {} s; {unasked} of {listed} device(s) were not asked and are treated as not having answered",
            budget.as_secs()
        );
    }
    Ok(audited)
}

/// How far a running audit has got, shared between the worker that runs it
/// and the window that says so. Counts only.
///
/// `(0, 0)` until the listing has landed — which on SANE is most of the wait —
/// so a reader can tell "still listing" from "listed none".
#[derive(Clone, Debug, Default)]
pub struct AuditProgress(Arc<AuditCounters>);

/// [`AuditProgress`]'s two numbers.
#[derive(Debug, Default)]
struct AuditCounters {
    /// Devices probed so far, answered or not.
    probed: AtomicUsize,
    /// Devices the listing returned.
    listed: AtomicUsize,
}

impl AuditProgress {
    /// Record that `probed` of `listed` devices have been asked. `(0, 0)`
    /// resets it before an audit starts.
    pub fn record(&self, probed: usize, listed: usize) {
        self.0.listed.store(listed, Ordering::Relaxed);
        self.0.probed.store(probed, Ordering::Relaxed);
    }

    /// `(probed, listed)`; `(0, 0)` before the listing has landed.
    #[must_use]
    pub fn snapshot(&self) -> (usize, usize) {
        (
            self.0.probed.load(Ordering::Relaxed),
            self.0.listed.load(Ordering::Relaxed),
        )
    }
}

/// Probe every device in listing order, telling `report` how each one went.
///
/// The body of [`ScannerBackend::audit`]'s default, split out so that what it
/// reports is a unit test. A failed probe used to be dropped with `.ok()`: on
/// the LMDE front desk (2026-12-14) that left a window with no scanner in it,
/// a log with nothing in it, and no way to tell a driver that refused to open
/// from a device that was never asked. `report` gets the device's address, how
/// long the probe took, and the error when there was one — none of which is
/// personal data. The device is still kept with `capabilities: None`, as
/// [`AuditedDevice`] says it must be.
///
/// `may_probe` is asked before each device. One it refuses is kept the same
/// way and not reported, because nothing was asked of it.
pub fn audit_in_sequence<M, P, R>(
    devices: Vec<ScannerDevice>,
    may_probe: M,
    probe: P,
    mut report: R,
) -> Vec<AuditedDevice>
where
    M: Fn() -> bool,
    P: Fn(&str) -> Result<ScannerCapabilities, ScanError>,
    R: FnMut(&str, Duration, Option<&ScanError>),
{
    devices
        .into_iter()
        .map(|device| {
            if !may_probe() {
                return AuditedDevice {
                    device,
                    capabilities: None,
                };
            }
            let started = Instant::now();
            let outcome = probe(&device.name);
            report(&device.name, started.elapsed(), outcome.as_ref().err());
            AuditedDevice {
                capabilities: outcome.ok(),
                device,
            }
        })
        .collect()
}

/// [`audit_in_sequence`]'s report, written to the log.
///
/// The duration is at info because it is the number that explains a slow
/// audit: `scanimage --help -d DEVICE` re-enumerated every backend, measured
/// at 8 to 14 s **per device** on the front desk (2026-12-14). The probe that
/// replaced it takes 0.02 to 0.30 s there (2026-12-15). The failure is at warn with the driver's
/// own words, which name devices and transport states and never a document.
fn log_probe(device: &str, elapsed: Duration, failure: Option<&ScanError>) {
    log::info!("scanner: probed {device} in {} ms", elapsed.as_millis());
    if let Some(err) = failure {
        log::warn!("scanner: {device} did not answer its probe: {err}");
    }
}

/// A backend that reaches no hardware and says so on every call.
///
/// What an application's scan worker drives under `cargo test`, where the
/// platform backend must never run: drawing the scanning window starts an
/// audit, and two unit tests were executing the real `scanimage` (and the WIA
/// stack on Windows) that way. Every call answers [`ScanError::Unsupported`],
/// which the `scanimage` backend never returns and WIA returns only from
/// the WIA module's off-Windows stub, so a test can tell "nothing was touched"
/// from "a scanner was asked and found nothing".
#[derive(Clone, Copy, Debug, Default)]
pub struct UnavailableBackend;

impl ScannerBackend for UnavailableBackend {
    fn list_devices(&self) -> Result<Vec<ScannerDevice>, ScanError> {
        Err(ScanError::Unsupported)
    }

    fn capabilities(&self, _device: &str) -> Result<ScannerCapabilities, ScanError> {
        Err(ScanError::Unsupported)
    }

    fn acquire(&self, _request: &ScanRequest) -> Result<Vec<ScannedPage>, ScanError> {
        Err(ScanError::Unsupported)
    }
}

/// How long the parallel audit waits for a device before reporting it as not
/// connected.
///
/// Measured 2026-09-10 on a desktop with eleven registered scanners: the nine
/// that were switched off or absent failed in **0.01 s** each, both online
/// scanners answered in **0.02 s** (an ES-400 over USB) and **0.23 s** (a
/// Brother MFP over WSD) — and two registered-but-unreachable **eSCL** entries
/// blocked inside `CreateDevice` for **51 s and 121 s**. Probed one after
/// another, that is a three-minute "Looking…" for a list that was knowable in
/// a quarter of a second. Eight seconds is generous for a driver that is
/// merely slow to load and short enough that a dead network entry costs the
/// operator eight seconds once rather than two minutes every time.
pub const AUDIT_DEADLINE: Duration = Duration::from_secs(8);

/// Probe every device at once and stop waiting at `deadline`.
///
/// One thread per device, each calling `probe` (which must set up whatever
/// per-thread state it needs — the WIA backend initialises COM per call).
/// Results are gathered in listing order; a device that has not answered by
/// the deadline is reported with `capabilities: None`, exactly as one that
/// answered "offline" is, because to the operator those are the same fact.
///
/// A thread still blocked at the deadline is **abandoned, not killed**: there
/// is no way to interrupt a COM call, so it finishes on its own — minutes
/// later for an unreachable network device — and its late answer is dropped
/// on a closed channel. Repeated audits can therefore accumulate a few
/// parked threads until Windows gives up on each; that is bounded by the
/// device count per audit and preferable to the alternative, which is the
/// audit taking as long as the slowest dead device.
pub fn audit_in_parallel<F>(devices: Vec<ScannerDevice>, deadline: Duration, probe: F) -> Vec<AuditedDevice>
where
    F: Fn(&str) -> Result<ScannerCapabilities, ScanError> + Send + Sync + 'static,
{
    let probe = Arc::new(probe);
    let (tx, rx) = mpsc::channel::<(usize, Option<ScannerCapabilities>)>();
    let total = devices.len();
    let mut results: Vec<Option<ScannerCapabilities>> = (0..total).map(|_| None).collect();

    for (index, device) in devices.iter().enumerate() {
        let tx = tx.clone();
        let probe = Arc::clone(&probe);
        let name = device.name.clone();
        let spawned = thread::Builder::new()
            .name(format!("scanner-audit-{index}"))
            .spawn(move || {
                let capabilities = probe(&name).ok();
                // A send after the deadline lands on a closed channel; that is
                // the expected fate of a late answer, not an error.
                drop(tx.send((index, capabilities)));
            });
        if let Err(err) = spawned {
            log::warn!("scanner: could not start an audit thread: {err}");
        }
    }
    drop(tx);

    let started = Instant::now();
    let mut answered: usize = 0;
    while answered < total {
        let remaining = deadline.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        match rx.recv_timeout(remaining) {
            Ok((index, capabilities)) => {
                if let Some(slot) = results.get_mut(index) {
                    *slot = capabilities;
                }
                answered = answered.saturating_add(1);
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
        }
    }
    let abandoned = total.saturating_sub(answered);
    if abandoned > 0 {
        log::warn!(
            "scanner: audit stopped waiting after {:.1} s; {abandoned} of {total} device(s) had not answered and are reported as not connected",
            deadline.as_secs_f64()
        );
    }

    devices
        .into_iter()
        .zip(results)
        .map(|(device, capabilities)| AuditedDevice { device, capabilities })
        .collect()
}

/// What every entry of the device list starts with, so that it can be told
/// from anything else on `scanimage`'s stdout.
///
/// `scanimage` prints text in a `-f` format that is not a `%` field as it
/// stands (checked with 1.2.1 and the SANE `test` backend).
pub const DEVICE_ENTRY_MARKER: &str = "@@paperpath-device@@";

/// The `scanimage -f` format string [`parse_device_list`] expects.
///
/// Kept beside its parser, and built from its marker, so the two cannot drift
/// apart. Field order is device address, vendor, model, type — matching
/// [`ScannerDevice`].
#[must_use]
pub fn device_list_format() -> String {
    format!("{DEVICE_ENTRY_MARKER}%d|%v|%m|%t%n")
}

/// What [`parse_device_list`] made of `scanimage`'s stdout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceListing {
    /// The devices listed, in order.
    pub devices: Vec<ScannerDevice>,
    /// How many lines held something other than one whole entry.
    ///
    /// A count, because it is for the log: the text can be a page another
    /// machine on the network served.
    pub unexpected_lines: usize,
}

/// Parse the output of `scanimage -f` driven by [`device_list_format`].
///
/// The formatted list is used rather than the prose `scanimage -L` output
/// (``device `x' is a Epson ES-500W ESC/I-2``) because that sentence has no
/// reliable boundary between model and type.
///
/// Malformed lines are skipped rather than failing the whole listing: one
/// unparseable device should not hide the others.
///
/// **Only what follows [`DEVICE_ENTRY_MARKER`] is an entry.** The drivers share
/// `scanimage`'s stdout, and on the front desk SANE's `escl` backend now and
/// then prints the network printer's whole HTML status page there, several
/// times over. Taking every line for a device made about a hundred scanners of
/// it. The page's last line has no newline, so the first real entry is on the
/// same line, which is why the marker is looked for anywhere in one.
#[must_use]
pub fn parse_device_list(stdout: &str) -> DeviceListing {
    let mut listing = DeviceListing::default();
    for line in stdout.lines().map(str::trim).filter(|line| !line.is_empty()) {
        // The last marker: an entry ends its line, so anything ahead of it,
        // an entry cut short included, is not one.
        let (before, entry) = line.rsplit_once(DEVICE_ENTRY_MARKER).unwrap_or((line, ""));
        let device = parse_device_entry(entry);
        if device.is_none() || !before.is_empty() {
            listing.unexpected_lines = listing.unexpected_lines.saturating_add(1);
        }
        listing.devices.extend(device);
    }
    listing
}

/// One entry of the device list, without its marker: all four fields, and an
/// address to open the device by.
fn parse_device_entry(entry: &str) -> Option<ScannerDevice> {
    let mut fields = entry.split('|').map(|field| field.trim().to_owned());
    let device = ScannerDevice {
        name: fields.next()?,
        vendor: fields.next()?,
        model: fields.next()?,
        kind: fields.next()?,
    };
    (!device.name.is_empty()).then_some(device)
}

/// Strip the trailing `[default]` annotation from an option's value spec.
///
/// And any annotation before it: `scanimage` prints the current value and
/// then the option's standing, so an advanced option ends `[Color] [advanced]`
/// and stripping one group left `[Color]` glued to the last value.
fn without_default_annotation(spec: &str) -> &str {
    let mut spec = spec
        .rfind('[')
        .map_or_else(|| spec.trim(), |open| spec.get(..open).unwrap_or(spec).trim());
    while spec.ends_with(']') {
        let Some(open) = spec.rfind('[') else {
            break;
        };
        spec = spec.get(..open).unwrap_or(spec).trim();
    }
    spec
}

/// How `scanimage` marks an option the frontend cannot set: one the hardware
/// selects (a button, a switch), and one that can only be read.
///
/// `scanimage -A` prints both; `--help` printed neither. From `print_option`
/// in sane-backends' `frontend/scanimage.c`, not from a captured device.
const UNSETTABLE_ANNOTATIONS: [&str; 2] = ["[hardware]", "[read-only]"];

/// Expand a `min..max` resolution range into the conventional SANE ladder.
///
/// Some backends advertise a continuous range rather than a list. Offering a
/// free-form number entry for that would invite unsupported values, so the
/// range is reduced to the standard steps that fall inside it.
///
/// **A quantised range keeps its quantisation**.
/// `scanimage` prints one as `50..600dpi (in steps of 100)`; only ladder
/// values on the `min + k * step` grid are offered. The step used to be
/// dropped — and with it the parse, so the list came back empty, which reads
/// as "anything" — and a device rounding 200 to 250 was offered 200. That is
/// reading what the driver says, not narrowing it on a theory (quirk 10).
fn resolutions_from_range(spec: &str) -> Vec<u32> {
    const LADDER: [u32; 10] = [50, 75, 100, 150, 200, 240, 300, 400, 600, 1200];
    let (range, step) = match spec.split_once("(in steps of") {
        Some((range, step)) => (
            range,
            step.trim()
                .trim_end_matches(')')
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|step| *step > 0),
        ),
        None => (spec, None),
    };
    let Some((low, high)) = range.split_once("..") else {
        return Vec::new();
    };
    let low: u32 = low.trim().parse().unwrap_or(0);
    let high: u32 = high.trim().trim_end_matches("dpi").trim().parse().unwrap_or(0);
    if high < low {
        return Vec::new();
    }
    LADDER
        .into_iter()
        .filter(|dpi| *dpi >= low && *dpi <= high)
        .filter(|dpi| step.is_none_or(|step| dpi.saturating_sub(low).checked_rem(step) == Some(0)))
        .collect()
}

/// Parse a device's option listing: `scanimage -d DEVICE -A`, which is what
/// the probe runs, or the device-specific half of `scanimage --help -d DEVICE`.
/// The option lines are the same in both (compared 2026-12-14 on the SANE
/// `test` backend, sane-backends 1.2.1 and 1.4.0); `-A` adds the options a
/// frontend cannot set, which are skipped here.
///
/// Reads only the three options the module drives — `--source`, `--mode` and
/// `--resolution`. Everything else the backend advertises is left alone
/// precisely because the module does not set it: `--adf-crp` in particular is
/// accepted by `sane-epsonds` and silently does nothing, so cropping is done on
/// the decoded image instead.
///
/// Handles both value forms backends emit:
///
/// ```text
///     --source ADF Front|ADF Duplex [ADF Front]
///     --resolution 50|75|100|150|200|240|300|360|400|600dpi [50]
///     --resolution 50..600dpi [50]
/// ```
#[must_use]
pub fn parse_capabilities(help_stdout: &str) -> ScannerCapabilities {
    let mut caps = ScannerCapabilities::default();

    for line in help_stdout.lines() {
        let line = line.trim();
        let Some((option, rest)) = line.split_once(' ') else {
            continue;
        };
        // Sending `--source X` to a scanner whose source is read-only is a
        // refused scan, so such a line offers nothing — exactly what `--help`
        // said about it by leaving it out.
        if UNSETTABLE_ANNOTATIONS
            .iter()
            .any(|mark| rest.trim_end().ends_with(mark))
        {
            continue;
        }
        let spec = without_default_annotation(rest);
        if spec.is_empty() {
            continue;
        }

        match option {
            "--source" => {
                caps.sources = spec
                    .split('|')
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .collect();
            }
            "--mode" => {
                caps.modes = spec
                    .split('|')
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .collect();
            }
            "--resolution" => {
                caps.resolutions = if spec.contains("..") {
                    resolutions_from_range(spec)
                } else {
                    spec.split('|')
                        .filter_map(|value| value.trim().trim_end_matches("dpi").trim().parse().ok())
                        .collect()
                };
                caps.resolutions.sort_unstable();
                caps.resolutions.dedup();
            }
            _ => {}
        }
    }

    caps
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verbatim from `scanimage --help -d epsonds:libusb:001:002` against the
    /// Epson ES-500W on 2026-08-28. Kept exact — the `dpi` suffix on the last
    /// resolution and the space inside `ADF Duplex` are the two things most
    /// likely to break a naive parser.
    const ES500W_HELP: &str = "\
Options specific to device `epsonds:libusb:001:002':
  Standard:
    --source ADF Front|ADF Duplex [ADF Front]
        Selects the scan source (such as a document-feeder).
    --mode Lineart|Gray|Color [Color]
        Selects the scan mode (e.g., lineart, monochrome, or color).
    --depth 1|8bit [8]
    --resolution 50|75|100|150|200|240|300|360|400|600dpi [50]
        Sets the resolution of the scanned image.
    -l 0..215.9mm [0]
    -y 0..393.7mm [393.7]
    --adf-skew[=(yes|no)] [no]
    --adf-crp[=(yes|no)] [yes]
";

    #[test]
    fn parses_the_es500w_option_surface() {
        let caps = parse_capabilities(ES500W_HELP);
        assert_eq!(caps.sources, vec!["ADF Front", "ADF Duplex"]);
        assert_eq!(caps.modes, vec!["Lineart", "Gray", "Color"]);
        assert_eq!(caps.resolutions, vec![50, 75, 100, 150, 200, 240, 300, 360, 400, 600]);
    }

    #[test]
    fn finds_the_duplex_source_by_name() {
        let caps = parse_capabilities(ES500W_HELP);
        assert!(caps.supports_duplex());
        assert_eq!(caps.duplex_source(), Some("ADF Duplex"));
    }

    #[test]
    fn prefers_color_and_300_dpi() {
        let caps = parse_capabilities(ES500W_HELP);
        assert_eq!(caps.preferred_capture_mode(), Some("Color"));
        // 300 is a measured choice, not a guess: it feeds rigid cards reliably
        // and is the resolution a license PDF417 decodes from after upscaling.
        assert_eq!(caps.preferred_resolution(), Some(300));
    }

    #[test]
    fn every_backends_spelling_of_bitonal_is_recognised() {
        // The whole no-lineart rule hangs off this predicate, so it is
        // matched against the names three backends actually use rather than
        // against SANE's alone.
        for name in [
            "Lineart",
            "lineart",
            "Line Art",
            "Halftone",
            "BlackAndWhite1",
            "Black & White",
            "bitonal",
        ] {
            assert!(is_bitonal_mode(name), "{name} is one bit per pixel");
        }
        for name in ["Gray", "gray", "Gray", "Grayscale", "Color", "RGB24"] {
            assert!(!is_bitonal_mode(name), "{name} keeps its gray levels");
        }
        assert!(is_gray_mode("Gray") && is_gray_mode("grayscale"));
        // Either spelling: drivers are not all American.
        assert!(is_gray_mode("Grey") && is_gray_mode("Greyscale"));
        assert!(!is_gray_mode("Color") && !is_gray_mode("Lineart"));
    }

    #[test]
    fn the_es500w_offers_gray_and_color_for_capture_but_never_lineart() {
        // Capabilities stay honest — `modes` is what the device said — and
        // the filtering happens where a mode is offered for capture.
        let caps = parse_capabilities(ES500W_HELP);
        assert_eq!(
            caps.modes,
            vec!["Lineart", "Gray", "Color"],
            "the device's own answer is reported unchanged"
        );
        assert_eq!(caps.capture_modes(), vec!["Gray", "Color"]);
        assert!(caps.advertises_bitonal_mode(), "so the UI can say why");
        assert!(!caps.only_offers_bitonal());
        assert_eq!(caps.gray_capture_mode(), Some("Gray"));
    }

    #[test]
    fn only_a_scanner_known_to_be_black_backed_has_a_black_backing() {
        let black = ["cardscan:"];
        // Whatever bus address it has today.
        for device in ["cardscan:libusb:001:007", "cardscan:libusb:003:012"] {
            assert_eq!(backing_of(device, &black), Background::Dark, "{device}");
        }
        // Everything else keeps the white rules: other backends, a WIA id, no
        // device, and names that only mention the scanner.
        for device in [
            "epsonds:libusb:002:002",
            "airscan:e0:Brother MFC-L2820DW",
            r"{6BDD1FC6-810F-11D0-BEC7-08002BE2092F}\0001",
            "",
            "cardscan",
            "cardscanx:libusb:001:007",
            "test:cardscan:0",
        ] {
            assert_eq!(backing_of(device, &black), Background::Light, "{device}");
        }
        assert_eq!(backing_of("cardscan:libusb:001:007", &[]), Background::Light);
    }

    #[test]
    fn a_device_that_only_does_black_and_white_offers_nothing_to_capture_with() {
        let caps = ScannerCapabilities {
            sources: vec!["Flatbed".to_owned()],
            modes: vec!["Lineart".to_owned(), "Halftone".to_owned()],
            resolutions: vec![300],
        };
        assert!(
            caps.capture_modes().is_empty(),
            "nothing here is worth capturing a clinical page with"
        );
        assert!(caps.only_offers_bitonal());
        assert_eq!(caps.preferred_capture_mode(), None);
        assert_eq!(caps.gray_capture_mode(), None);
        // Nothing to move a stored `Lineart` onto, so it is not moved — the
        // device is refused for capture instead.
        assert_eq!(caps.snap_capture_mode("Lineart"), None);
    }

    #[test]
    fn an_unreported_mode_list_means_unknown_and_not_refused() {
        // Exactly how an empty resolution list is read: silence is the
        // backend not saying. Reading it as "this scanner offers nothing"
        // would take a working device away from the front desk.
        let caps = ScannerCapabilities::default();
        assert!(
            caps.capture_modes().is_empty(),
            "an unreported list filters to an unreported list"
        );
        assert!(!caps.only_offers_bitonal(), "unknown is not bitonal-only");
        assert!(!caps.advertises_bitonal_mode());
        assert_eq!(caps.preferred_capture_mode(), None);
        assert_eq!(
            caps.snap_capture_mode("Gray"),
            None,
            "a capture mode is left alone whatever the surface says"
        );
    }

    #[test]
    fn a_stored_lineart_mode_snaps_to_gray_and_says_so() {
        let caps = parse_capabilities(ES500W_HELP);
        let Some(snap) = caps.snap_capture_mode("Lineart") else {
            panic!("a bitonal mode always moves when the device has somewhere to move it");
        };
        assert_eq!(snap.requested, "Lineart");
        assert_eq!(snap.used, "Gray", "gray is the smallest change that reads");
        // Display, not Debug — this sentence reaches the front desk, and it
        // is the same shape as `ResolutionSnap`'s.
        let sentence = snap.to_string();
        assert!(sentence.contains("Lineart") && sentence.contains("Gray"));
        assert!(sentence.contains("discards content"), "{sentence}");

        // Nothing moves a mode that was already fine.
        assert_eq!(caps.snap_capture_mode("Gray"), None);
        assert_eq!(caps.snap_capture_mode("Color"), None);
    }

    #[test]
    fn a_color_only_device_snaps_lineart_to_color() {
        // No gray to fall back to, so the replacement is what the device has
        // rather than nothing at all.
        let caps = ScannerCapabilities {
            sources: vec!["Flatbed".to_owned()],
            modes: vec!["Lineart".to_owned(), "Color".to_owned()],
            resolutions: vec![300],
        };
        assert_eq!(
            caps.snap_capture_mode("Lineart"),
            Some(ModeSnap {
                requested: "Lineart".to_owned(),
                used: "Color".to_owned()
            })
        );
    }

    #[test]
    fn falls_back_to_the_nearest_resolution_when_300_is_absent() {
        let caps = ScannerCapabilities {
            resolutions: vec![100, 200, 400],
            ..ScannerCapabilities::default()
        };
        // 200 and 400 are both 100 away, and the tie rounds up: a page can be
        // downsampled afterwards and cannot be sharpened. This is the same
        // rule seeding and snapping use, deliberately — see
        // `nearest_supported_resolution`.
        assert_eq!(caps.preferred_resolution(), Some(400));
    }

    /// The ES-500W's ADF item as it answered on 2026-09-09. Its *device*
    /// property store advertises seven values; this is what the item accepts,
    /// and the item is what a transfer is configured against.
    fn es500w_adf_item() -> ScannerCapabilities {
        ScannerCapabilities {
            sources: vec!["ADF Front".to_owned(), "ADF Duplex".to_owned()],
            modes: vec!["Lineart".to_owned(), "Gray".to_owned(), "Color".to_owned()],
            resolutions: vec![100, 300],
        }
    }

    #[test]
    fn the_nearest_supported_value_rounds_a_tie_up() {
        // 200 is exactly between the ES-500W ADF's two values. Rounding down
        // would halve the capture; rounding up costs bytes and is recoverable.
        assert_eq!(nearest_supported_resolution(200, &[100, 300]), Some(300));
        assert_eq!(nearest_supported_resolution(150, &[100, 300]), Some(100));
        assert_eq!(nearest_supported_resolution(300, &[100, 300]), Some(300));
        assert_eq!(nearest_supported_resolution(5000, &[100, 300]), Some(300));
    }

    #[test]
    fn an_unknown_list_snaps_nothing_rather_than_offering_nothing() {
        // Empty means "the backend did not say", which is a different fact
        // from "this scanner accepts nothing" — and the difference decides
        // whether an operator gets a picker or a blank.
        assert_eq!(nearest_supported_resolution(200, &[]), None);
        let unknown = ScannerCapabilities::default();
        assert!(unknown.offers_resolution(200), "silence is not refusal");
        assert_eq!(unknown.snap_resolution(200), None);
        assert_eq!(unknown.preferred_resolution(), None);
    }

    #[test]
    fn the_measured_es500w_failure_snaps_instead_of_reaching_the_driver() {
        // The shipped bug: the Document profile defaulted to 200 dpi, the
        // settings page offered it, and the scan died with
        // `properties 6147 = 200 and 6148 = 200: The parameter is incorrect`.
        let caps = es500w_adf_item();
        assert!(!caps.offers_resolution(200));
        let Some(snap) = caps.snap_resolution(200) else {
            panic!("200 dpi is not on this item and must be moved");
        };
        assert_eq!(snap.requested, 200);
        assert_eq!(snap.used, 300);
        // Display, not Debug: this sentence reaches a front-desk operator.
        assert_eq!(
            snap.to_string(),
            "This scanner does not offer 200 dpi, so 300 dpi is used instead."
        );
    }

    #[test]
    fn a_supported_resolution_is_left_exactly_alone() {
        let caps = es500w_adf_item();
        assert!(caps.offers_resolution(300));
        assert_eq!(caps.snap_resolution(300), None);
        assert_eq!(caps.snap_resolution(100), None);
        assert_eq!(caps.preferred_resolution(), Some(300));
    }

    #[test]
    fn expands_a_continuous_resolution_range() {
        let caps = parse_capabilities("    --resolution 50..600dpi [50]\n");
        assert_eq!(caps.resolutions, vec![50, 75, 100, 150, 200, 240, 300, 400, 600]);
    }

    #[test]
    fn a_stepped_resolution_range_offers_only_values_on_its_steps() {
        // `scanimage` prints a quantised range as
        // `min..max (in steps of N)`. The step used to be dropped — worse, it
        // broke the parse, the list came back empty, and empty reads as
        // "anything" — so 200 was offered and sent to a device that rounds it.
        let stepped = parse_capabilities("    --resolution 50..600dpi (in steps of 100) [50]\n");
        assert_eq!(stepped.resolutions, vec![50, 150], "on the 50 + 100k grid only");
        assert!(!stepped.offers_resolution(200));

        let fine = parse_capabilities("    --resolution 75..1200dpi (in steps of 1) [300]\n");
        assert_eq!(fine.resolutions, vec![75, 100, 150, 200, 240, 300, 400, 600, 1200]);

        let by_75 = parse_capabilities("    --resolution 75..600dpi (in steps of 75) [300]\n");
        assert_eq!(by_75.resolutions, vec![75, 150, 300, 600]);
    }

    #[test]
    fn simplex_only_device_reports_no_duplex() {
        let caps = parse_capabilities("    --source Flatbed|ADF [Flatbed]\n");
        assert!(!caps.supports_duplex());
        assert_eq!(caps.duplex_source(), None);
    }

    #[test]
    fn finds_the_simplex_source_beside_the_duplex_one() {
        // The ES-500W surface: the only two sources are the feeder's, and a
        // single-sided pass is `ADF Front`.
        let caps = parse_capabilities(ES500W_HELP);
        assert_eq!(caps.simplex_source(), Some("ADF Front"));
        assert_eq!(caps.duplex_source(), Some("ADF Duplex"));
    }

    #[test]
    fn simplex_prefers_the_feeder_over_the_flatbed() {
        // A flatbed-and-feeder device lists the glass first. "Scan
        // single-sided" on a stack means the stack, so the feeder wins even
        // though it is listed second.
        let caps = parse_capabilities("    --source Flatbed|ADF Front|ADF Duplex [Flatbed]\n");
        assert_eq!(caps.simplex_source(), Some("ADF Front"));
    }

    #[test]
    fn simplex_falls_back_to_the_flatbed_when_that_is_all_there_is() {
        let caps = parse_capabilities("    --source Flatbed [Flatbed]\n");
        assert_eq!(caps.simplex_source(), Some("Flatbed"));
    }

    #[test]
    fn a_duplex_only_device_offers_its_duplex_source_as_the_simplex_one() {
        // Nothing else exists to scan with. Scanning both sides of a
        // single-sided page wastes a page; refusing to scan wastes the
        // morning. See `simplex_source`'s third preference.
        let caps = parse_capabilities("    --source ADF Duplex [ADF Duplex]\n");
        assert_eq!(caps.simplex_source(), Some("ADF Duplex"));
        assert_eq!(caps.duplex_source(), Some("ADF Duplex"));
    }

    #[test]
    fn a_device_with_no_sources_has_neither() {
        let caps = ScannerCapabilities::default();
        assert_eq!(caps.simplex_source(), None);
        assert_eq!(caps.duplex_source(), None);
    }

    fn fake_device(name: &str) -> ScannerDevice {
        ScannerDevice {
            name: name.to_owned(),
            vendor: "Test".to_owned(),
            model: name.to_owned(),
            kind: "fake".to_owned(),
        }
    }

    fn fake_capabilities() -> ScannerCapabilities {
        ScannerCapabilities {
            sources: vec!["ADF Front".to_owned()],
            modes: vec!["Gray".to_owned()],
            resolutions: vec![300],
        }
    }

    #[test]
    fn a_parallel_audit_stops_waiting_at_the_deadline_and_keeps_listing_order() {
        // The measured shape: two prompt devices and one that blocks for far
        // longer than anyone should wait — an unreachable eSCL entry took
        // 121 s inside CreateDevice on 2026-09-10.
        let devices = vec![fake_device("fast-a"), fake_device("stuck"), fake_device("fast-b")];
        let started = Instant::now();
        // Generous margins: the prompt probes only have to be scheduled
        // within the deadline, and on a machine busy with the rest of the
        // suite 300 ms was sometimes not enough for that.
        let audited = audit_in_parallel(devices, Duration::from_millis(1_500), |name| {
            if name == "stuck" {
                thread::sleep(Duration::from_secs(10));
            }
            Ok(fake_capabilities())
        });
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(6),
            "took {elapsed:?}; the deadline did not hold"
        );
        let names: Vec<&str> = audited.iter().map(|a| a.device.name.as_str()).collect();
        assert_eq!(names, ["fast-a", "stuck", "fast-b"], "listing order is preserved");
        assert!(audited[0].is_connected() && audited[2].is_connected());
        assert!(
            !audited[1].is_connected(),
            "the device that never answered is not connected"
        );
    }

    #[test]
    fn a_parallel_audit_returns_as_soon_as_every_device_has_answered() {
        let devices = vec![fake_device("a"), fake_device("b"), fake_device("c")];
        let started = Instant::now();
        let audited = audit_in_parallel(devices, Duration::from_secs(30), |_| Ok(fake_capabilities()));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "it must not wait out the deadline"
        );
        assert!(audited.iter().all(AuditedDevice::is_connected));
    }

    /// A backend with two listed devices, one of which will not open.
    struct OneDeadDevice;

    impl ScannerBackend for OneDeadDevice {
        fn list_devices(&self) -> Result<Vec<ScannerDevice>, ScanError> {
            Ok(vec![fake_device("gone"), fake_device("here")])
        }

        fn capabilities(&self, device: &str) -> Result<ScannerCapabilities, ScanError> {
            if device == "gone" {
                Err(ScanError::Backend {
                    detail: "scanimage: open of device gone failed: Invalid argument".to_owned(),
                })
            } else {
                Ok(fake_capabilities())
            }
        }

        fn acquire(&self, _request: &ScanRequest) -> Result<Vec<ScannedPage>, ScanError> {
            Err(ScanError::Unsupported)
        }
    }

    #[test]
    fn a_sequential_audit_reports_every_probe_and_why_a_failed_one_failed() {
        // 2026-12-14: a failed probe was dropped with `.ok()`, so a scanner
        // whose driver refused to open left nothing in the log at all.
        let backend = OneDeadDevice;
        let devices = backend.list_devices().unwrap();
        let mut reports: Vec<(String, Option<String>)> = Vec::new();
        let audited = audit_in_sequence(
            devices,
            || true,
            |name| backend.capabilities(name),
            |device, _elapsed, failure| {
                reports.push((device.to_owned(), failure.map(ToString::to_string)));
            },
        );

        assert_eq!(
            reports,
            [
                (
                    "gone".to_owned(),
                    Some(
                        "The scanner reported an error: scanimage: open of device gone failed: Invalid argument"
                            .to_owned()
                    )
                ),
                ("here".to_owned(), None),
            ],
            "one report per probe, in listing order, with the failure's own words"
        );
        assert!(!audited[0].is_connected(), "and the dead device is still kept");
        assert!(audited[1].is_connected());
    }

    #[test]
    fn an_audit_in_listing_order_says_how_far_it_has_got() {
        // Once when the listing lands, then after every probe — the dead
        // device counts, because it was asked and the wait for it is over.
        let seen = std::cell::RefCell::new(Vec::new());
        let audited = audit_in_listing_order(&OneDeadDevice, AUDIT_BUDGET, &|probed, listed| {
            seen.borrow_mut().push((probed, listed));
        })
        .unwrap();
        assert_eq!(*seen.borrow(), [(0, 2), (1, 2), (2, 2)]);
        assert_eq!(audited.len(), 2);

        // The shared counter the window reads: nothing before the listing.
        let progress = AuditProgress::default();
        assert_eq!(progress.snapshot(), (0, 0));
        let writer = progress.clone();
        drop(audit_in_listing_order(
            &OneDeadDevice,
            AUDIT_BUDGET,
            &|probed, listed| {
                writer.record(probed, listed);
            },
        ));
        assert_eq!(progress.snapshot(), (2, 2));
    }

    /// A backend on a clock only it moves: listing and each probe take what
    /// they are said to, without anybody waiting.
    struct OnTheClock {
        now: std::cell::Cell<Duration>,
        listing: Duration,
        /// Each device, how long its probe takes, and whether it answers.
        devices: Vec<(String, Duration, bool)>,
        asked: std::cell::RefCell<Vec<String>>,
    }

    impl OnTheClock {
        fn new(listing: Duration, devices: Vec<(String, Duration, bool)>) -> Self {
            Self {
                now: std::cell::Cell::new(Duration::ZERO),
                listing,
                devices,
                asked: std::cell::RefCell::default(),
            }
        }

        fn pass(&self, time: Duration) {
            self.now.set(self.now.get().saturating_add(time));
        }

        /// The audit under the real budget, and what `progress` heard last.
        fn audit_on_its_clock(&self) -> (Vec<AuditedDevice>, (usize, usize)) {
            let last = std::cell::Cell::new((0, 0));
            let audited = audit_on_clock(self, AUDIT_BUDGET, &|| self.now.get(), &|probed, listed| {
                last.set((probed, listed));
            })
            .unwrap();
            (audited, last.get())
        }
    }

    impl ScannerBackend for OnTheClock {
        fn list_devices(&self) -> Result<Vec<ScannerDevice>, ScanError> {
            self.pass(self.listing);
            Ok(self.devices.iter().map(|(name, ..)| fake_device(name)).collect())
        }

        fn capabilities(&self, device: &str) -> Result<ScannerCapabilities, ScanError> {
            self.asked.borrow_mut().push(device.to_owned());
            let (_, takes, answers) = self.devices.iter().find(|(name, ..)| name == device).unwrap();
            self.pass(*takes);
            if *answers {
                Ok(fake_capabilities())
            } else {
                Err(ScanError::TimedOut {
                    seconds: takes.as_secs(),
                })
            }
        }

        fn acquire(&self, _request: &ScanRequest) -> Result<Vec<ScannedPage>, ScanError> {
            Err(ScanError::Unsupported)
        }
    }

    /// What `scanimage -f` took on the front desk, 2026-12-15.
    const MEASURED_LISTING: Duration = Duration::from_millis(11_500);

    #[test]
    fn an_audit_that_spends_its_budget_stops_asking_and_keeps_who_answered() {
        // The front desk's endless search: one scanner, then a hundred names
        // that are no device at about 10 s each, over a quarter of an hour.
        let mut devices = vec![("real".to_owned(), Duration::from_millis(300), true)];
        devices.extend((0..100).map(|line| (format!("noise-{line}"), Duration::from_secs(10), false)));
        let backend = OnTheClock::new(MEASURED_LISTING, devices);
        let (audited, progress) = backend.audit_on_its_clock();

        // 11.8 s in when the first of them is asked, 61.8 s after the fifth.
        assert_eq!(
            *backend.asked.borrow(),
            ["real", "noise-0", "noise-1", "noise-2", "noise-3", "noise-4"]
        );
        assert_eq!(progress, (6, 101), "a device nobody asked is not counted as checked");
        assert_eq!(audited.len(), 101, "every listed device is kept");
        let connected: Vec<&str> = audited
            .iter()
            .filter(|entry| entry.is_connected())
            .map(|entry| entry.device.name.as_str())
            .collect();
        assert_eq!(connected, ["real"], "and the scanner that answered is offered");
    }

    #[test]
    fn one_wedged_device_does_not_cost_the_others_their_turn() {
        // The measured listing and probe times with the first device running
        // into the `scanimage` backend's 30 s timeout.
        let backend = OnTheClock::new(
            MEASURED_LISTING,
            vec![
                ("wedged".to_owned(), Duration::from_secs(30), false),
                ("a".to_owned(), Duration::from_millis(300), true),
                ("b".to_owned(), Duration::from_millis(20), true),
            ],
        );
        let (audited, progress) = backend.audit_on_its_clock();
        assert_eq!(progress, (3, 3));
        assert!(!audited[0].is_connected());
        assert!(audited[1].is_connected() && audited[2].is_connected());
    }

    #[test]
    fn a_backend_with_its_own_audit_keeps_it_when_asked_to_report() {
        // WIA overrides `audit` (parallel, under a deadline) and nothing
        // else. The worker calls `audit_reporting`, whose default must run
        // that override, not the sequential pass.
        struct OwnAudit;
        impl ScannerBackend for OwnAudit {
            fn list_devices(&self) -> Result<Vec<ScannerDevice>, ScanError> {
                Err(ScanError::Unsupported)
            }

            fn capabilities(&self, _device: &str) -> Result<ScannerCapabilities, ScanError> {
                Err(ScanError::Unsupported)
            }

            fn acquire(&self, _request: &ScanRequest) -> Result<Vec<ScannedPage>, ScanError> {
                Err(ScanError::Unsupported)
            }

            fn audit(&self) -> Result<Vec<AuditedDevice>, ScanError> {
                Ok(vec![AuditedDevice {
                    device: fake_device("own"),
                    capabilities: Some(fake_capabilities()),
                }])
            }
        }

        let audited = OwnAudit
            .audit_reporting(&|_, _| panic!("the default reports nothing"))
            .unwrap();
        assert_eq!(audited.len(), 1);
        assert_eq!(audited[0].device.name, "own");
    }

    /// An excerpt of `scanimage -d test:0 -A -n` (sane-backends 1.2.1, the
    /// SANE `test` backend, 2026-12-14): its lines 1-23 and 74-86 of 146,
    /// each as printed. The leading blank line and the `All options` header
    /// are how this listing differs from `--help`'s, and two of the
    /// `[inactive]` bool options are among those `--help` leaves out. 1.4.0
    /// prints the same `--mode`, `--resolution` and `--source` lines.
    const TEST_BACKEND_ALL_OPTIONS: &str = "
All options specific to device `test:0':
  Scan Mode:
    --mode Gray|Color [Gray]
        Selects the scan mode (e.g., lineart, monochrome, or color).
    --depth 1|8|16 [8]
        Number of bits per sample, typical values are 1 for \"line-art\" and 8
        for multibit scans.
    --hand-scanner[=(yes|no)] [no]
        Simulate a hand-scanner.  Hand-scanners do not know the image height a
        priori.  Instead, they return a height of -1.  Setting this option
        allows one to test whether a frontend can handle this correctly.  This
        option also enables a fixed width of 11 cm.
    --three-pass[=(yes|no)] [inactive]
        Simulate a three-pass scanner. In color mode, three frames are
        transmitted.
    --three-pass-order RGB|RBG|GBR|GRB|BRG|BGR [inactive]
        Set the order of frames in three-pass color mode.
    --resolution 1..1200dpi (in steps of 1) [0.000762939]
        Sets the resolution of the scanned image.
    --source Flatbed|Automatic Document Feeder [Flatbed]
        If Automatic Document Feeder is selected, the feeder will be 'empty'
        after 10 scans.
  Bool test options:
    --bool-soft-select-soft-detect[=(yes|no)] [inactive]
        (1/6) Bool test option that has soft select and soft detect (and
        advanced) capabilities. That's just a normal bool option.
    --bool-hard-select-soft-detect[=(yes|no)] [inactive]
        (2/6) Bool test option that has hard select and soft detect (and
        advanced) capabilities. That means the option can't be set by the
        frontend but by the user (e.g. by pressing a button at the device).
    --bool-hard-select[=(yes|no)] [inactive]
        (3/6) Bool test option that has hard select (and advanced)
        capabilities. That means the option can't be set by the frontend but by
        the user (e.g. by pressing a button at the device) and can't be read by
        the frontend.

";

    #[test]
    fn the_all_options_listing_parses_like_the_help_listing() {
        let caps = parse_capabilities(TEST_BACKEND_ALL_OPTIONS);
        assert_eq!(caps.sources, vec!["Flatbed", "Automatic Document Feeder"]);
        assert_eq!(caps.modes, vec!["Gray", "Color"]);
        // A continuous range, reduced to the ladder.
        assert_eq!(caps.resolutions, vec![50, 75, 100, 150, 200, 240, 300, 400, 600, 1200]);

        // The same three lines under `--help`'s header read the same.
        let as_help = TEST_BACKEND_ALL_OPTIONS.replace("\nAll options specific", "\nOptions specific");
        assert_ne!(as_help, TEST_BACKEND_ALL_OPTIONS);
        assert_eq!(parse_capabilities(&as_help), caps);
    }

    #[test]
    fn the_card_option_surface_parses_from_an_all_options_listing() {
        // A sheet-fed card scanner's three options as reported from the LMDE
        // front desk on 2026-12-14 — the option lines only, laid out as `-A`
        // lays them out; this is **not** a verbatim capture of that device's
        // `-A` output, which has not been taken.
        let caps = parse_capabilities(
            "
All options specific to device `cardscan:libusb:001:007':
    --mode Color|Gray [Gray]
    --source ADF Front|ADF Back|ADF Duplex [ADF Front]
    --resolution 600|300|200|100dpi [100]
",
        );
        assert_eq!(caps.modes, vec!["Color", "Gray"]);
        assert_eq!(caps.sources, vec!["ADF Front", "ADF Back", "ADF Duplex"]);
        assert_eq!(
            caps.resolutions,
            vec![100, 200, 300, 600],
            "listed high to low, offered sorted"
        );
        assert_eq!(caps.duplex_source(), Some("ADF Duplex"));
    }

    #[test]
    fn an_option_the_frontend_cannot_set_is_not_offered() {
        // Built from `print_option` in sane-backends' `scanimage.c`, not
        // captured: `-A` lists read-only and hardware-selected options, which
        // `--help` never did. Offering one is offering a refused scan.
        let caps = parse_capabilities(
            "
All options specific to device `fixed:0':
    --source Flatbed [Flatbed] [read-only]
    --mode Gray|Color [Gray] [hardware]
    --resolution 100|200|300dpi [200]
",
        );
        assert!(caps.sources.is_empty(), "{:?}", caps.sources);
        assert!(caps.modes.is_empty(), "{:?}", caps.modes);
        assert_eq!(caps.resolutions, vec![100, 200, 300]);
    }

    #[test]
    fn an_advanced_option_does_not_keep_its_default_as_a_value() {
        // `[advanced]` follows the current value in both listings, and
        // stripping one bracket group left "Color [Gray]" as a mode.
        let caps = parse_capabilities(
            "    --mode Gray|Color [Gray] [advanced]\n    --source ADF Front|ADF Duplex [inactive]\n",
        );
        assert_eq!(caps.modes, vec!["Gray", "Color"]);
        // An inactive option is still read, as it always was.
        assert_eq!(caps.sources, vec!["ADF Front", "ADF Duplex"]);
    }

    #[test]
    fn the_default_audit_keeps_a_device_that_would_not_open() {
        // The trait default is the path SANE takes; one dead device must not
        // hide the scanner listed after it.
        let audited = OneDeadDevice.audit().unwrap();
        let names: Vec<&str> = audited.iter().map(|a| a.device.name.as_str()).collect();
        assert_eq!(names, ["gone", "here"]);
        assert!(!audited[0].is_connected() && audited[1].is_connected());
    }

    #[test]
    fn the_unavailable_backend_answers_unsupported_to_everything() {
        // The sentinel the module's tests rely on: seeing `Unsupported` is
        // how they know neither `scanimage` nor WIA was asked.
        let backend = UnavailableBackend;
        assert_eq!(backend.list_devices(), Err(ScanError::Unsupported));
        assert_eq!(backend.capabilities("any"), Err(ScanError::Unsupported));
        assert_eq!(backend.acquire(&ScanRequest::default()), Err(ScanError::Unsupported));
        assert_eq!(backend.audit(), Err(ScanError::Unsupported));
    }

    #[test]
    fn a_parallel_audit_reports_a_failed_probe_as_not_connected() {
        let devices = vec![fake_device("gone"), fake_device("here")];
        let audited = audit_in_parallel(devices, Duration::from_secs(5), |name| {
            if name == "gone" {
                Err(ScanError::Backend {
                    detail: "offline".to_owned(),
                })
            } else {
                Ok(fake_capabilities())
            }
        });
        assert!(!audited[0].is_connected());
        assert!(audited[1].is_connected());
    }

    #[test]
    fn an_audited_device_is_connected_only_when_it_answered() {
        // The whole point of the audit: a WIA entry existing proves nothing,
        // so `is_connected` reports the capabilities read, not the listing.
        let listed = ScannerDevice {
            name: "wia:{6BDD1FC6}\\0000".to_owned(),
            ..ScannerDevice::default()
        };
        let offline = AuditedDevice {
            device: listed.clone(),
            capabilities: None,
        };
        assert!(!offline.is_connected());

        let answered = AuditedDevice {
            device: listed,
            capabilities: Some(parse_capabilities(ES500W_HELP)),
        };
        assert!(answered.is_connected());
    }

    #[test]
    fn parses_a_formatted_device_list() {
        let listing = parse_device_list(&format!(
            "{DEVICE_ENTRY_MARKER}epsonds:libusb:001:002|Epson|ES-500W|ESC/I-2\n\
             {DEVICE_ENTRY_MARKER}fujitsu:fi-800R:12345|FUJITSU|fi-800R|scanner\n"
        ));
        assert_eq!(listing.unexpected_lines, 0);
        let devices = listing.devices;
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "epsonds:libusb:001:002");
        assert_eq!(devices[0].display_label(), "Epson ES-500W");
        assert_eq!(devices[1].model, "fi-800R");
    }

    #[test]
    fn device_list_skips_blank_nameless_and_short_entries() {
        let listing = parse_device_list(&format!(
            "\n\n{DEVICE_ENTRY_MARKER}|Epson|ES-500W|x\n\
             {DEVICE_ENTRY_MARKER}cut:short|Epson|ES-5\n\
             {DEVICE_ENTRY_MARKER}real:dev|V|M|T\n"
        ));
        assert_eq!(listing.devices.len(), 1);
        assert_eq!(listing.devices[0].name, "real:dev");
        assert_eq!(listing.unexpected_lines, 2, "a blank line is not worth a warning");
    }

    /// The four entries the front desk lists (2026-12-15), as the marked
    /// format prints them.
    fn listed_entries() -> String {
        [
            "epsonds:libusb:002:002|Epson|ES-400|ESC/I-2",
            "airscan:e0:Brother MFC-L2820DW|eSCL|Brother MFC-L2820DW|ip=192.0.2.17",
            "cardscan:libusb:001:009|Acme|CardScan 100|sheetfed scanner",
            "epsonscan2:ES-400:583030303030303031:esci2:usb:ES0128:342|EPSON|ES-400:583030303030303031|flatbed scanner",
        ]
        .map(|entry| format!("{DEVICE_ENTRY_MARKER}{entry}\n"))
        .concat()
    }

    /// A made-up status page of the shape the printer's has: no newline after
    /// its last line, and lines that would pass for an entry but for the
    /// marker.
    const STATUS_PAGE: &str = "<!DOCTYPE html>
<html lang=\"en\"><head><title>Example printer</title>

<script>
var ready = a || b || c || d;
</script></head>
<body><p>Status | Toner | Paper | Ready</p>
<script>poll();</script></body></html>";

    #[test]
    fn a_printers_web_page_in_the_device_list_is_not_a_hundred_scanners() {
        // `escl` prints the page several times ahead of the list; the first
        // entry, the one it found, shares the page's last line.
        let stdout = format!(
            "{STATUS_PAGE}\n{STATUS_PAGE}\n{STATUS_PAGE}{DEVICE_ENTRY_MARKER}escl:https://192.0.2.17:443|Brother|MFC-L2820DW|flatbed scanner\n{}",
            listed_entries()
        );
        let listing = parse_device_list(&stdout);
        let names: Vec<&str> = listing.devices.iter().map(|device| device.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "escl:https://192.0.2.17:443",
                "epsonds:libusb:002:002",
                "airscan:e0:Brother MFC-L2820DW",
                "cardscan:libusb:001:009",
                "epsonscan2:ES-400:583030303030303031:esci2:usb:ES0128:342",
            ]
        );
        assert_eq!(listing.devices[0].vendor, "Brother");
        assert_eq!(listing.devices[0].kind, "flatbed scanner");
        // Seven lines with text per page, the shared one included.
        assert_eq!(listing.unexpected_lines, 21);
    }

    #[test]
    fn a_clean_list_reports_nothing_unexpected() {
        let listing = parse_device_list(&listed_entries());
        assert_eq!(listing.devices.len(), 4);
        assert_eq!(listing.devices[2].display_label(), "Acme CardScan 100");
        assert_eq!(listing.unexpected_lines, 0);
    }

    #[test]
    fn a_page_with_no_entry_lists_no_device() {
        let listing = parse_device_list(STATUS_PAGE);
        assert!(listing.devices.is_empty(), "{:?}", listing.devices);
        assert_eq!(listing.unexpected_lines, 7);
    }

    #[test]
    fn display_label_falls_back_to_the_address_rather_than_fabricating() {
        let device = ScannerDevice {
            name: "epsonds:libusb:001:002".to_owned(),
            ..ScannerDevice::default()
        };
        assert_eq!(device.display_label(), "epsonds:libusb:001:002");
    }

    #[test]
    fn a_page_never_prints_its_bytes() {
        let page = ScannedPage {
            bytes: b"somebody's driving licence".to_vec(),
            content_type: "image/png",
            delivered_dpi: Some(300),
        };
        let printed = format!("{page:?}");
        assert!(printed.contains("<26 bytes>") && printed.contains("image/png"), "{printed}");
        assert!(!printed.contains("115") && !printed.contains("licence"), "{printed}");
    }

    #[test]
    fn scan_request_has_no_scan_area_fields() {
        // Guards the module-doc invariant: constraining the scan window jams
        // rigid cards. If someone adds geometry here, this stops compiling
        // only if they also update the literal — which is the prompt to read
        // why it is absent.
        let request = ScanRequest {
            device: "d".to_owned(),
            source: "ADF Duplex".to_owned(),
            mode: "Color".to_owned(),
            resolution: 300,
        };
        assert_eq!(request.resolution, 300);
    }
}
