//! Windows Image Acquisition (WIA 2.0) scanner access, behind a small safe API.
//!
//! Drives scanners on Windows without vendor software, the way `sane` does on
//! Linux. Three blocking calls — [`list_devices`], [`capabilities`],
//! [`acquire`] — or [`WiaBackend`] for the shared [`crate::ScannerBackend`]
//! trait.
//!
//! WIA 2.0 is a 64-bit COM API that Windows ships, every scanner with a modern
//! driver exposes, and network multifunction devices register themselves
//! against. It needs no broker process and no vendor SDK. Every COM call (and
//! so every `unsafe`) lives in one private module.
//!
//! ## Non-Windows targets
//!
//! Everything compiles everywhere. Off Windows the calls return
//! [`WiaError::Unsupported`], so a caller needs no `cfg` of its own.


// The capability decoding below is only reached from the COM module.
#![cfg_attr(not(windows), allow(dead_code))]

use thiserror::Error;

mod backend;
#[cfg(windows)]
mod com;

pub use backend::WiaBackend;

/// A scanner WIA can see.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WiaDevice {
    /// WIA device id, passed back to address this device. Opaque; the only
    /// field safe to round-trip.
    pub id: String,
    /// Friendly name, e.g. `nScan 690gt`.
    pub name: String,
    /// Manufacturer as the driver reports it.
    pub manufacturer: String,
    /// Driver's description string.
    pub description: String,
}

impl WiaDevice {
    /// Manufacturer and name for display, falling back to whatever is present.
    /// Never fabricates a label.
    #[must_use]
    pub fn display_label(&self) -> String {
        let vendor = self.manufacturer.trim();
        let name = self.name.trim();
        match (vendor.is_empty(), name.is_empty()) {
            (false, false) => format!("{vendor} {name}"),
            (false, true) => vendor.to_owned(),
            (true, false) => name.to_owned(),
            (true, true) => self.id.clone(),
        }
    }
}

/// What one device can be asked to do.
///
/// Sources and modes are plain strings rather than an enum so this maps
/// directly onto the caller's existing SANE-shaped capability type; the values
/// are chosen to match the vocabulary SANE uses for the same concepts.
///
/// ## Resolutions and modes belong to the *item*, not the device
///
/// A WIA device and the child item that actually transfers an image are two
/// property stores, and they do not agree. Measured 2026-09-09: an Epson
/// ES-500W advertises 75/100/150/200/300/400/600 dpi at the device, while the
/// `Feeder` item it scans from accepts **100 and 300 only** — a request for
/// 200 dpi is refused with `The parameter is incorrect` after the operator
/// has already loaded the paper. [`Self::resolutions`] and [`Self::modes`] are
/// therefore read from the item [`acquire`] will transfer from, so what is
/// offered and what is accepted are the same list by construction.
///
/// They are still one list per device rather than one per source: [`acquire`]
/// drives the first transferable item whatever source is named, so a
/// per-source map would describe items no scan ever reaches. See the
/// improvement list in `src/com.rs`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WiaCapabilities {
    /// Paper sources the device advertises, e.g. `ADF Front`, `ADF Duplex`,
    /// `Flatbed`.
    pub sources: Vec<String>,
    /// Color modes, e.g. `Lineart`, `Gray`, `Color`, as the transfer item
    /// advertises them.
    pub modes: Vec<String>,
    /// Resolutions in dots per inch the transfer item accepts, ascending.
    pub resolutions: Vec<u32>,
    /// The device's optical (true) horizontal resolution, which bounds the
    /// list above. Reported separately because it is the honest ceiling —
    /// anything past it is interpolation.
    pub optical_dpi: u32,
}

impl WiaCapabilities {
    /// The duplex source, if the device has one.
    #[must_use]
    pub fn duplex_source(&self) -> Option<&str> {
        self.sources
            .iter()
            .find(|source| source.to_ascii_lowercase().contains("duplex"))
            .map(String::as_str)
    }

    /// Whether one pass can capture both sides.
    #[must_use]
    pub fn supports_duplex(&self) -> bool {
        self.duplex_source().is_some()
    }
}

// ---------------------------------------------------------------------------
// Property attributes — the pure half
// ---------------------------------------------------------------------------
//
// `IWiaPropertyStorage::GetPropertyAttributes` answers with a flag word and a
// vector **whose layout the flag word decides**: element `[0]` is a count in
// one shape, a minimum in another, and a value in its own right in a third.
// The COM layer decides the shape; the arithmetic lives here, where it is
// ordinary integer code that compiles and is tested on every platform.

/// The conventional document-scanner resolution ladder.
///
/// Used only where a driver expresses resolution as a **range** rather than a
/// list: offering every step between 50 and 1200 dpi would amount to a
/// free-form number entry, so the range is reduced to the standard steps
/// inside it. A driver that sends a list is believed verbatim — that list is
/// the whole point of reading the attributes at all.
const RESOLUTION_LADDER: [u32; 8] = [75, 100, 150, 200, 300, 400, 600, 1200];

/// Index of the first real element of a `WIA_PROP_LIST` vector.
///
/// WIA packs a list as `[count, nominal, values…]` — `WIA_LIST_COUNT`,
/// `WIA_LIST_NOM`, then `WIA_LIST_VALUES` onwards. Reading element `[0]` as a
/// value is how a device ends up advertising a count as a resolution.
const LIST_VALUES: usize = 2;

/// `WIA_RANGE_MIN` — element `[0]` of a range vector.
const RANGE_MIN: usize = 0;
/// `WIA_RANGE_MAX` — element `[2]`; `[1]` is the nominal.
const RANGE_MAX: usize = 2;
/// `WIA_RANGE_STEP` — element `[3]`.
const RANGE_STEP: usize = 3;

/// `WIA_DATA_THRESHOLD`, one bit per pixel — WIA's name for `Lineart`.
const DATA_THRESHOLD: i64 = 0;
/// `WIA_DATA_GRAYSCALE` — WIA's name for `Gray`.
const DATA_GRAYSCALE: i64 = 2;
/// `WIA_DATA_COLOR` — WIA's name for `Color`.
const DATA_COLOR: i64 = 3;

/// How a WIA driver expressed one property's valid values.
///
/// Decided from the `WIA_PROP_*` flag word in the COM layer, so the layout
/// rules below need no Windows types to state or to test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PropertyShape {
    /// `WIA_PROP_LIST`: `[count, nominal, values…]`.
    List,
    /// `WIA_PROP_RANGE`: `[min, nominal, max, step]`.
    Range,
    /// `WIA_PROP_FLAG`: `[nominal, valid-bits]` — a bitmask over meanings, not
    /// a set of values, so nothing enumerable comes out of it.
    Flag,
    /// No shape flag at all: every element is a value in its own right.
    Plain,
}

/// The discrete values `elems` describes under `shape`.
///
/// Empty for a [`PropertyShape::Range`] (which describes bounds, not a set),
/// for a [`PropertyShape::Flag`] (a mask), and for a list whose count slot was
/// all the driver sent. **Empty means "the driver described no set"**, which
/// is the caller's signal to fall back — never a licence to offer nothing.
pub(crate) fn attribute_values(shape: PropertyShape, elems: &[i64]) -> Vec<i64> {
    match shape {
        PropertyShape::List => elems.get(LIST_VALUES..).unwrap_or_default().to_vec(),
        PropertyShape::Plain => elems.to_vec(),
        PropertyShape::Range | PropertyShape::Flag => Vec::new(),
    }
}

/// The `(min, max, step)` a [`PropertyShape::Range`] vector describes.
fn attribute_range(elems: &[i64]) -> Option<(i64, i64, i64)> {
    Some((
        *elems.get(RANGE_MIN)?,
        *elems.get(RANGE_MAX)?,
        *elems.get(RANGE_STEP).unwrap_or(&1),
    ))
}

/// The ladder steps inside `min..=max` that land on `step`.
///
/// A `step` of zero (or one a driver sent nonsensically) filters nothing
/// rather than dividing by it.
fn ladder_within(min: i64, max: i64, step: i64) -> Vec<u32> {
    RESOLUTION_LADDER
        .into_iter()
        .filter(|dpi| i64::from(*dpi) >= min && i64::from(*dpi) <= max)
        .filter(|dpi| {
            i64::from(*dpi)
                .saturating_sub(min)
                .checked_rem(step)
                .is_none_or(|remainder| remainder == 0)
        })
        .collect()
}

/// The resolutions a `WIA_IPS_XRES` attribute vector describes, ascending and
/// deduplicated.
///
/// Empty when the driver described none — an ES-500W's `Auto` item answers
/// with no shape flag and an empty variant, and the honest reading of that is
/// "unknown", not "nothing".
pub(crate) fn resolutions_from_attribute(shape: PropertyShape, elems: &[i64]) -> Vec<u32> {
    let mut dpi: Vec<u32> = if shape == PropertyShape::Range {
        let Some((min, max, step)) = attribute_range(elems) else {
            return Vec::new();
        };
        ladder_within(min, max, step)
    } else {
        attribute_values(shape, elems)
            .into_iter()
            .filter_map(|value| u32::try_from(value).ok())
            .filter(|dpi| *dpi > 0)
            .collect()
    };
    dpi.sort_unstable();
    dpi.dedup();
    dpi
}

/// The color-mode names a `WIA_IPA_DATATYPE` attribute vector describes.
///
/// Only the three data types [`acquire`] can actually ask for are named, in
/// the `Lineart` / `Gray` / `Color` order the SANE side uses — a device that
/// also advertises `WIA_DATA_RAW_RGB` or `WIA_DATA_AUTO` is not offering the
/// operator a mode this crate knows how to request, and listing it would put
/// an unusable choice in a picker.
///
/// Empty when the driver described no set, which is the caller's signal to
/// fall back to the WIA-standard three.
pub(crate) fn modes_from_attribute(shape: PropertyShape, elems: &[i64]) -> Vec<String> {
    let advertised = attribute_values(shape, elems);
    [
        (DATA_THRESHOLD, "Lineart"),
        (DATA_GRAYSCALE, "Gray"),
        (DATA_COLOR, "Color"),
    ]
    .into_iter()
    .filter(|(value, _)| advertised.contains(value))
    .map(|(_, name)| name.to_owned())
    .collect()
}

/// One acquisition, described the way the SANE side describes one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WiaRequest {
    /// [`WiaDevice::id`] of the scanner to drive.
    pub device_id: String,
    /// One of [`WiaCapabilities::sources`].
    pub source: String,
    /// One of [`WiaCapabilities::modes`].
    pub mode: String,
    /// One of [`WiaCapabilities::resolutions`].
    pub resolution: u32,
}

impl WiaRequest {
    /// Whether this request asks for both sides in one pass.
    #[must_use]
    pub fn is_duplex(&self) -> bool {
        self.source.to_ascii_lowercase().contains("duplex")
    }
}

/// One captured side, held in memory.
///
/// Not `Serialize`: a captured page may be a patient's identity document.
///
/// ## Always PNG
///
/// WIA devices hand back **uncompressed BMP** — a 300 dpi color side measured
/// 35.5 MB on an ES-400, and a duplex pass is two of those per sheet. Each page
/// is transcoded to PNG as it comes off the scanner and the BMP is dropped
/// immediately, so a batch accumulates compressed pages rather than tens of
/// megabytes apiece.
///
/// Re-encoding also makes this backend's output identical to the SANE
/// backend's, which already produces PNG. That is what lets one `ScannerBackend`
/// contract cover both without special cases downstream.
///
/// PNG rather than JPEG deliberately: it is lossless, and these pages become
/// clinical documents and identity photographs where introducing compression
/// artefacts is not a trade worth making silently.
#[derive(Clone, PartialEq, Eq)]
pub struct WiaPage {
    /// PNG-encoded image bytes.
    pub bytes: Vec<u8>,
    /// Always `image/png`. Retained as a field so a caller need not assume.
    pub content_type: String,
    /// The resolution the page was delivered at: the driver's `WIA_IPS_XRES`
    /// readback after the request was written, else the raw image header's
    /// density. `None` when neither said. The PNG in [`Self::bytes`] carries
    /// no density of its own, so this is the only place the answer survives.
    pub delivered_dpi: Option<u32>,
}

// Written by hand so that `{:?}` can never print a scanned page: only how much
// of one there is.
impl std::fmt::Debug for WiaPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WiaPage")
            .field("bytes", &format_args!("<{} bytes>", self.bytes.len()))
            .field("content_type", &self.content_type)
            .field("delivered_dpi", &self.delivered_dpi)
            .finish()
    }
}

/// Why a WIA call could not be completed.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum WiaError {
    /// This build or platform has no WIA.
    #[error("scanning through WIA is only available on Windows")]
    Unsupported,

    /// COM could not be started on this thread.
    #[error("could not initialise COM: {detail}")]
    ComInit {
        /// Underlying error text.
        detail: String,
    },

    /// The WIA device manager could not be created. Usually means the Windows
    /// Image Acquisition service is stopped.
    #[error("could not reach the Windows Image Acquisition service: {detail}")]
    DeviceManager {
        /// Underlying error text.
        detail: String,
    },

    /// No scanners are connected.
    #[error("no scanners were found")]
    NoDevices,

    /// The requested device id is not present.
    #[error("that scanner is no longer connected")]
    DeviceNotFound,

    /// The device is registered with Windows but not reachable right now.
    ///
    /// Distinct from [`Self::DeviceNotFound`] and worth its own message: WIA
    /// remembers every scanner a machine has ever seen, so enumeration
    /// legitimately lists devices that are unplugged, powered down, or (for a
    /// network multifunction device) asleep. That is a state the operator can
    /// fix, not a fault.
    #[error("that scanner is offline — check it is powered on and connected")]
    DeviceOffline,

    /// The feeder was empty when the scan started.
    #[error("the document feeder is empty — load the pages and try again")]
    PaperEmpty,

    /// The transport jammed.
    #[error("the document feeder jammed — clear it before scanning again")]
    PaperJam,

    /// The transfer was stopped at the caller's request.
    #[error("the scan was cancelled")]
    Cancelled,

    /// The scanner is busy with another job.
    #[error("the scanner is busy with another job")]
    Busy,

    /// The device produced an image format this build cannot label.
    ///
    /// Refused rather than guessed: handing the caller bytes under the wrong
    /// MIME type would put an undecodable image in a chart.
    #[error("the scanner returned an image format this build does not recognise")]
    UnsupportedFormat,

    /// A captured page could not be decoded or re-encoded.
    #[error("a scanned page could not be converted: {detail}")]
    Transcode {
        /// Codec error text. Structural only — no image content.
        detail: String,
    },

    /// A WIA call failed.
    #[error("the scanner driver reported an error: {detail}")]
    Driver {
        /// Underlying error text. Driver and property names only — WIA never
        /// sees document content, so this cannot carry PHI.
        detail: String,
    },
}

/// Every scanner WIA can currently see.
///
/// # Errors
/// [`WiaError::Unsupported`] off Windows, [`WiaError::DeviceManager`] when the
/// imaging service is unavailable, or [`WiaError::NoDevices`] when nothing is
/// connected.
pub fn list_devices() -> Result<Vec<WiaDevice>, WiaError> {
    #[cfg(windows)]
    {
        com::list_devices()
    }
    #[cfg(not(windows))]
    {
        Err(WiaError::Unsupported)
    }
}

/// What `device_id` can be asked to do.
///
/// # Errors
/// [`WiaError::Unsupported`] off Windows, [`WiaError::DeviceNotFound`] when the
/// scanner has gone away, or [`WiaError::Driver`] when the device cannot be
/// interrogated.
pub fn capabilities(device_id: &str) -> Result<WiaCapabilities, WiaError> {
    #[cfg(windows)]
    {
        com::capabilities(device_id)
    }
    #[cfg(not(windows))]
    {
        let _ = device_id;
        Err(WiaError::Unsupported)
    }
}

/// Run one acquisition, returning every side the pass produced.
///
/// A duplex request yields two pages per sheet, front first.
///
/// # Errors
/// [`WiaError::PaperEmpty`] when nothing was loaded, [`WiaError::PaperJam`]
/// when the transport stalled, [`WiaError::DeviceOffline`] when the scanner is
/// unreachable, or [`WiaError::Driver`] for anything else the driver reports.
pub fn acquire(request: &WiaRequest) -> Result<Vec<WiaPage>, WiaError> {
    acquire_cancellable(request, &crate::backend::CancelToken::new())
}

/// [`acquire`], stoppable: once `cancel` is cancelled, the driver is asked to
/// stop the transfer (`IWiaTransfer::Cancel`) the next time it reports
/// progress or asks for a page, and the call answers [`WiaError::Cancelled`].
///
/// What the driver then does is its own business. Measured: an Ambir nScan
/// 690gt ran its sheet out and was ready again in about four seconds; an Epson
/// ES-400 accepted the cancel, scanned its sheet to the end anyway, and after
/// one of two such runs refused every scan until it was power-cycled. A
/// driver that has hung is not reached at all.
///
/// # Errors
/// As [`acquire`], plus [`WiaError::Cancelled`].
pub fn acquire_cancellable(
    request: &WiaRequest,
    cancel: &crate::backend::CancelToken,
) -> Result<Vec<WiaPage>, WiaError> {
    #[cfg(windows)]
    {
        com::acquire(request, cancel)
    }
    #[cfg(not(windows))]
    {
        let _ = (request, cancel);
        Err(WiaError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_display_label_falls_back_rather_than_fabricating() {
        let device = WiaDevice {
            id: "{6BDD1FC6}\\0012".to_owned(),
            ..WiaDevice::default()
        };
        assert_eq!(device.display_label(), "{6BDD1FC6}\\0012");

        let named = WiaDevice {
            id: "x".to_owned(),
            name: "nScan 690gt".to_owned(),
            manufacturer: "Ambir Technology, Inc.".to_owned(),
            ..WiaDevice::default()
        };
        assert_eq!(named.display_label(), "Ambir Technology, Inc. nScan 690gt");
    }

    #[test]
    fn duplex_is_detected_by_name_like_the_sane_side() {
        let caps = WiaCapabilities {
            sources: vec!["ADF Front".to_owned(), "ADF Duplex".to_owned()],
            ..WiaCapabilities::default()
        };
        assert!(caps.supports_duplex());
        assert_eq!(caps.duplex_source(), Some("ADF Duplex"));

        let simplex = WiaCapabilities {
            sources: vec!["Flatbed".to_owned()],
            ..WiaCapabilities::default()
        };
        assert!(!simplex.supports_duplex());
    }

    #[test]
    fn duplex_is_read_from_the_source_name() {
        let duplex = WiaRequest {
            source: "ADF Duplex".to_owned(),
            ..WiaRequest::default()
        };
        assert!(duplex.is_duplex());

        let simplex = WiaRequest {
            source: "ADF Front".to_owned(),
            ..WiaRequest::default()
        };
        assert!(!simplex.is_duplex());
    }

    /// The `WIA_IPS_XRES` vector an ES-500W's `Feeder` item answered with on
    /// 2026-09-09, verbatim: `[count, nominal, values…]`.
    ///
    /// The device it hangs off advertises 75/100/150/200/300/400/600. The
    /// item accepts two of them, and the item is the one that governs — a
    /// request for 200 dpi came back `0x80070057 The parameter is incorrect`.
    const ES500W_FEEDER_XRES: [i64; 4] = [2, 100, 100, 300];

    /// The same read from a Brother `MFC-L2820DW`'s `Feeder` item, which
    /// nominates 300 and accepts three values.
    const BROTHER_FEEDER_XRES: [i64; 5] = [3, 300, 100, 200, 300];

    #[test]
    fn a_list_attribute_skips_its_count_and_nominal_slots() {
        // The bug this whole change exists to stop: reading `[0]` as a value
        // would advertise "2 dpi" on the ES-500W and hide 300.
        assert_eq!(
            resolutions_from_attribute(PropertyShape::List, &ES500W_FEEDER_XRES),
            vec![100, 300],
            "the ES-500W ADF's measured list"
        );
        assert_eq!(
            resolutions_from_attribute(PropertyShape::List, &BROTHER_FEEDER_XRES),
            vec![100, 200, 300]
        );
    }

    #[test]
    fn an_unshaped_or_stub_attribute_describes_nothing() {
        // The ES-500W's `Auto` item: no shape flag and an empty variant. The
        // honest reading is "unknown", so the caller falls back rather than
        // offering an empty picker.
        assert_eq!(resolutions_from_attribute(PropertyShape::Plain, &[]), Vec::<u32>::new());
        // A list carrying only its count and nominal is equally empty.
        assert_eq!(resolutions_from_attribute(PropertyShape::List, &[0, 300]), Vec::new());
        // A flag mask is a bitmask over meanings, not a value set.
        assert_eq!(resolutions_from_attribute(PropertyShape::Flag, &[300, 0x7]), Vec::new());
    }

    #[test]
    fn a_plain_vector_is_every_element() {
        assert_eq!(
            resolutions_from_attribute(PropertyShape::Plain, &[300, 100, 100]),
            vec![100, 300],
            "sorted and deduplicated"
        );
        // Nonsense a driver could send: negatives and zero are not
        // resolutions, and offering one would put an unusable value in a
        // picker.
        assert_eq!(
            resolutions_from_attribute(PropertyShape::Plain, &[-1, 0, 600]),
            vec![600]
        );
    }

    #[test]
    fn a_range_attribute_is_reduced_to_the_ladder_inside_it() {
        // `[min, nominal, max, step]`.
        assert_eq!(
            resolutions_from_attribute(PropertyShape::Range, &[100, 300, 600, 1]),
            vec![100, 150, 200, 300, 400, 600]
        );
        // A step the driver means: only multiples of 100 above the minimum.
        assert_eq!(
            resolutions_from_attribute(PropertyShape::Range, &[100, 300, 600, 100]),
            vec![100, 200, 300, 400, 600]
        );
        // A zero step divides nothing and filters nothing.
        assert_eq!(
            resolutions_from_attribute(PropertyShape::Range, &[300, 300, 300, 0]),
            vec![300]
        );
        // Too short to be a range at all.
        assert_eq!(
            resolutions_from_attribute(PropertyShape::Range, &[100, 300]),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn color_modes_come_out_in_the_sane_order_whatever_order_wia_sent() {
        // Measured on both the ES-500W's `Feeder` and the Brother's, which
        // list COLOR, GRAYSCALE, THRESHOLD in that order.
        let measured = [3, 3, 3, 2, 0];
        assert_eq!(
            modes_from_attribute(PropertyShape::List, &measured),
            vec!["Lineart", "Gray", "Color"]
        );
    }

    #[test]
    fn a_data_type_this_crate_cannot_request_is_not_offered() {
        // `WIA_DATA_RAW_RGB` (6) and `WIA_DATA_AUTO` (100) are real values a
        // driver may advertise; `acquire` has no way to ask for either, so
        // listing them would put an unusable choice in front of an operator.
        assert_eq!(
            modes_from_attribute(PropertyShape::List, &[3, 2, 6, 100, 2]),
            vec!["Gray"]
        );
        assert_eq!(modes_from_attribute(PropertyShape::Plain, &[]), Vec::<String>::new());
    }

    #[cfg(not(windows))]
    #[test]
    fn every_call_reports_unsupported_off_windows() {
        assert_eq!(list_devices(), Err(WiaError::Unsupported));
        assert_eq!(capabilities("anything"), Err(WiaError::Unsupported));
        assert_eq!(acquire(&WiaRequest::default()), Err(WiaError::Unsupported));
    }
}
