//! A stored choice of scanner and options, kept honest against the device.
//!
//! An application remembers which scanner to use and how, between runs. A
//! [`ScanProfile`] is that memory, and its methods are the rules that stop a
//! remembered choice from reaching a driver that will refuse it:
//!
//! * [`ScanProfile::seed_from`] fills what is still unset from what the device offers, never
//!   overwriting a choice and never choosing a one-bit mode.
//! * [`ScanProfile::reconcile`] moves a stored mode or resolution the device no longer accepts onto
//!   one it does, and reports the move so it can be said out loud.
//! * [`ScanProfile::request`] yields an acquisition only once every part of it is known.
//!
//! Every field is optional because nothing here guesses a device.

use serde::{
    Deserialize,
    Serialize,
};

use crate::backend::{
    ModeSnap,
    ResolutionSnap,
    ScanRequest,
    ScannerCapabilities,
    is_bitonal_mode,
    is_color_mode,
    nearest_supported_resolution,
};

/// What [`ScanProfile::seed_from`] reaches for when the profile says nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProfileDefaults<'a> {
    /// Prefer a gray mode over color when the device has one. Either way a
    /// one-bit mode is never chosen.
    pub prefer_gray: bool,
    /// The resolution wanted, in dpi. The nearest one available is taken, and
    /// a tie rounds up: a page can be downsampled afterwards, not sharpened.
    pub resolution: u32,
    /// The only resolutions the application can use, when it has such a
    /// limit; empty for "whatever the device offers". A device offering none
    /// of them, or reporting no list at all, seeds no resolution, and the
    /// profile stays incomplete.
    pub allowed_resolutions: &'a [u32],
}

impl ProfileDefaults<'static> {
    /// Sheets of text: gray, 200 dpi.
    pub const DOCUMENT: Self = Self {
        prefer_gray: true,
        resolution: 200,
        allowed_resolutions: &[],
    };

    /// A card: color, 300 dpi, the resolution a license barcode decodes from
    /// most reliably on the scanners measured.
    pub const CARD: Self = Self {
        prefer_gray: false,
        resolution: 300,
        allowed_resolutions: &[],
    };
}

/// The resolutions both `caps` and `defaults` allow. An empty device list
/// means the driver did not say, and then nothing is seeded: a resolution
/// nobody reported is a guess, and a guess reaches the driver on loaded paper.
fn seedable_resolutions(caps: &ScannerCapabilities, defaults: &ProfileDefaults<'_>) -> Vec<u32> {
    if defaults.allowed_resolutions.is_empty() {
        return caps.resolutions.clone();
    }
    defaults
        .allowed_resolutions
        .iter()
        .copied()
        .filter(|dpi| caps.resolutions.contains(dpi))
        .collect()
}

/// One scanner and the options chosen for it.
///
/// The field is `color_mode` rather than `mode` so it is not confused with
/// whatever an application calls its own scan modes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanProfile {
    /// The device's address, as its backend listed it.
    pub device: Option<String>,
    /// Chosen paper source, e.g. `ADF Duplex`.
    pub source: Option<String>,
    /// Chosen color mode, e.g. `Gray` or `Color`.
    pub color_mode: Option<String>,
    /// Chosen resolution in dots per inch.
    pub resolution: Option<u32>,
    /// Whether to trim each capture to its document. On by default: a
    /// sheet-fed scanner returns its full scan length, and an untrimmed card
    /// capture is mostly backing.
    pub trim_margins: bool,
}

impl Default for ScanProfile {
    fn default() -> Self {
        Self {
            device: None,
            source: None,
            color_mode: None,
            resolution: None,
            trim_margins: true,
        }
    }
}

/// What reconciling a profile against a device had to move. Two `Option`s in
/// one value, so a caller that reports one cannot silently drop the other.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileSnaps {
    /// The color mode that moved, if one did.
    pub color_mode: Option<ModeSnap>,
    /// The resolution that moved, if one did.
    pub resolution: Option<ResolutionSnap>,
}

impl ProfileSnaps {
    /// Whether nothing moved.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.color_mode.is_none() && self.resolution.is_none()
    }

    /// One sentence per move, for showing to the person scanning: mode first.
    #[must_use]
    pub fn messages(&self) -> Vec<String> {
        self.color_mode
            .iter()
            .map(ToString::to_string)
            .chain(self.resolution.iter().map(ToString::to_string))
            .collect()
    }
}

impl ScanProfile {
    /// Fill every option that is still `None` from what `caps` offers. Never
    /// overwrites a choice.
    ///
    /// * **Source:** the duplex one if there is one, else the first listed.
    /// * **Color mode:** gray when [`ProfileDefaults::prefer_gray`] and the device has it, else the
    ///   device's preferred capture mode. **A one-bit mode is never seeded**, not even as a
    ///   fallback: a device offering nothing else leaves the mode unset and the profile incomplete.
    /// * **Resolution:** the nearest to [`ProfileDefaults::resolution`] among those both the device
    ///   and the application allow.
    pub fn seed_from(&mut self, caps: &ScannerCapabilities, defaults: &ProfileDefaults<'_>) {
        if self.source.is_none() {
            self.source = caps
                .duplex_source()
                .map(ToOwned::to_owned)
                .or_else(|| caps.sources.first().cloned());
        }
        if self.color_mode.is_none() {
            let gray = if defaults.prefer_gray {
                caps.gray_capture_mode()
            } else {
                None
            };
            self.color_mode = gray.or_else(|| caps.preferred_capture_mode()).map(ToOwned::to_owned);
        }
        if self.resolution.is_none() {
            self.resolution = nearest_supported_resolution(defaults.resolution, &seedable_resolutions(caps, defaults));
        }
    }

    /// Move a stored resolution onto one `caps` accepts, reporting the move;
    /// [`None`] when nothing had to move.
    ///
    /// Seeding cannot cover this: it fills only what is unset, and the value
    /// needing to move is one already set, by an older settings file or for
    /// another scanner. The alternative is a driver error on paper already
    /// loaded.
    pub fn reconcile_resolution(&mut self, caps: &ScannerCapabilities) -> Option<ResolutionSnap> {
        let snap = caps.snap_resolution(self.resolution?)?;
        self.resolution = Some(snap.used);
        Some(snap)
    }

    /// Move a stored one-bit color mode onto one worth capturing with,
    /// reporting the move; [`None`] when nothing had to move, and when the
    /// device has nowhere to move it to.
    pub fn reconcile_color_mode(&mut self, caps: &ScannerCapabilities) -> Option<ModeSnap> {
        let snap = caps.snap_capture_mode(self.color_mode.as_deref()?)?;
        self.color_mode = Some(snap.used.clone());
        Some(snap)
    }

    /// Bring a stored profile into line with what the device says today:
    /// forget a source or mode it does not list, fill what is unset, and
    /// move a mode or resolution it will not accept. Returns what moved.
    pub fn reconcile(&mut self, caps: &ScannerCapabilities, defaults: &ProfileDefaults<'_>) -> ProfileSnaps {
        self.forget_unknown_options(caps);
        self.seed_from(caps, defaults);
        ProfileSnaps {
            color_mode: self.reconcile_color_mode(caps),
            resolution: self.reconcile_resolution(caps),
        }
    }

    /// Point the profile at a different device.
    ///
    /// A source name or a resolution belongs to the device that advertised
    /// it, so choosing another device clears the three options for
    /// [`Self::seed_from`] to refill. Re-choosing the same device is a no-op.
    pub fn set_device(&mut self, device: Option<String>) {
        if self.device == device {
            return;
        }
        self.device = device;
        self.source = None;
        self.color_mode = None;
        self.resolution = None;
    }

    /// Follow the *same* scanner to the address it answers at now.
    ///
    /// Unlike [`Self::set_device`] this keeps the options: SANE names a USB
    /// scanner by bus and address, which change on every replug, so a new
    /// name is not a new device.
    pub fn rebind_device(&mut self, device: String) {
        self.device = Some(device);
    }

    /// Whether `other` drives the same scanner with the same options: every
    /// field except [`Self::trim_margins`], which is not a device's.
    #[must_use]
    pub fn same_device_options(&self, other: &Self) -> bool {
        (&self.device, &self.source, &self.color_mode, self.resolution)
            == (&other.device, &other.source, &other.color_mode, other.resolution)
    }

    /// Clear a source or color mode `caps` does not list, for
    /// [`Self::seed_from`] to fill again.
    ///
    /// A stored name can come from an older driver or a damaged file. A
    /// one-bit mode is left for [`Self::reconcile_color_mode`], which moves it
    /// and says so. An empty list means the driver did not say, and clears
    /// nothing.
    pub fn forget_unknown_options(&mut self, caps: &ScannerCapabilities) {
        let unknown = |stored: &str, listed: &[String]| !listed.is_empty() && !listed.iter().any(|name| name == stored);
        if self
            .source
            .as_deref()
            .is_some_and(|source| unknown(source, &caps.sources))
        {
            self.source = None;
        }
        if self
            .color_mode
            .as_deref()
            .is_some_and(|mode| !is_bitonal_mode(mode) && unknown(mode, &caps.modes))
        {
            self.color_mode = None;
        }
    }

    /// The acquisition this profile describes, once every part of it is
    /// known; [`None`] while any of device, source, mode or resolution is
    /// unset.
    #[must_use]
    pub fn request(&self) -> Option<ScanRequest> {
        self.request_with_source(self.source.as_deref()?)
    }

    /// [`Self::request`], fed from `source` instead of the stored one: one
    /// profile behind a "scan both sides" and a "scan one side" button.
    #[must_use]
    pub fn request_with_source(&self, source: &str) -> Option<ScanRequest> {
        Some(ScanRequest {
            device: self.device.clone()?,
            source: source.to_owned(),
            mode: self.color_mode.clone()?,
            resolution: self.resolution?,
        })
    }

    /// This profile as a one-off color capture on the device `caps`
    /// describes, or [`None`] when that device has no color mode. Everything
    /// but the mode is kept. Returns a copy.
    #[must_use]
    pub fn for_color_capture(&self, caps: &ScannerCapabilities) -> Option<Self> {
        let color = caps.color_capture_mode()?;
        Some(Self {
            color_mode: Some(color.to_owned()),
            ..self.clone()
        })
    }

    /// Whether the chosen color mode is a color capture. Unset is not.
    #[must_use]
    pub fn is_color(&self) -> bool {
        self.color_mode.as_deref().is_some_and(is_color_mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(sources: &[&str], modes: &[&str], resolutions: &[u32]) -> ScannerCapabilities {
        ScannerCapabilities {
            sources: sources.iter().map(|s| (*s).to_owned()).collect(),
            modes: modes.iter().map(|s| (*s).to_owned()).collect(),
            resolutions: resolutions.to_vec(),
        }
    }

    fn feeder() -> ScannerCapabilities {
        caps(&["ADF Front", "ADF Duplex"], &["Lineart", "Gray", "Color"], &[100, 200, 300, 600])
    }

    #[test]
    fn seeding_fills_what_is_unset_and_never_overwrites_a_choice() {
        let mut document = ScanProfile::default();
        document.seed_from(&feeder(), &ProfileDefaults::DOCUMENT);
        assert_eq!(document.source.as_deref(), Some("ADF Duplex"));
        assert_eq!(document.color_mode.as_deref(), Some("Gray"));
        assert_eq!(document.resolution, Some(200));

        let mut card = ScanProfile::default();
        card.seed_from(&feeder(), &ProfileDefaults::CARD);
        assert_eq!(card.color_mode.as_deref(), Some("Color"));
        assert_eq!(card.resolution, Some(300));

        let mut chosen = ScanProfile {
            source: Some("ADF Front".to_owned()),
            resolution: Some(600),
            ..ScanProfile::default()
        };
        chosen.seed_from(&feeder(), &ProfileDefaults::DOCUMENT);
        assert_eq!(chosen.source.as_deref(), Some("ADF Front"));
        assert_eq!(chosen.resolution, Some(600));
    }

    #[test]
    fn a_one_bit_mode_is_never_seeded_even_when_it_is_all_there_is() {
        let mut profile = ScanProfile::default();
        profile.seed_from(&caps(&["Flatbed"], &["Lineart"], &[300]), &ProfileDefaults::DOCUMENT);
        assert_eq!(profile.color_mode, None);
        assert!(profile.request().is_none(), "incomplete rather than a capture that throws content away");
    }

    #[test]
    fn the_seeded_resolution_respects_the_applications_limit_and_rounds_a_tie_up() {
        let filing = ProfileDefaults {
            allowed_resolutions: &[200, 300],
            ..ProfileDefaults::DOCUMENT
        };
        // An ES-500W's feeder: 100 and 300. Only 300 is allowed.
        let mut profile = ScanProfile::default();
        profile.seed_from(&caps(&["ADF Duplex"], &["Gray"], &[100, 300]), &filing);
        assert_eq!(profile.resolution, Some(300));

        // Neither allowed value offered: no resolution, an incomplete profile.
        let mut profile = ScanProfile::default();
        profile.seed_from(&caps(&["ADF Duplex"], &["Gray"], &[75, 150, 600]), &filing);
        assert_eq!(profile.resolution, None);

        // The driver did not say: nothing is guessed, with a limit or without.
        let mut profile = ScanProfile::default();
        profile.seed_from(&caps(&["ADF Duplex"], &["Gray"], &[]), &filing);
        assert_eq!(profile.resolution, None);
        profile.seed_from(&caps(&["ADF Duplex"], &["Gray"], &[]), &ProfileDefaults::DOCUMENT);
        assert_eq!(profile.resolution, None);

        // No limit, and 200 falls between 100 and 300: the tie rounds up.
        let mut profile = ScanProfile::default();
        profile.seed_from(&caps(&["ADF Duplex"], &["Gray"], &[100, 300]), &ProfileDefaults::DOCUMENT);
        assert_eq!(profile.resolution, Some(300));
    }

    #[test]
    fn reconciling_moves_what_the_device_refuses_and_says_so() {
        let mut stored = ScanProfile {
            device: Some("scanner".to_owned()),
            source: Some("Tray 9".to_owned()),
            color_mode: Some("Lineart".to_owned()),
            resolution: Some(200),
            trim_margins: true,
        };
        let device = caps(&["ADF Front", "ADF Duplex"], &["Lineart", "Gray", "Color"], &[100, 300]);
        let snaps = stored.reconcile(&device, &ProfileDefaults::DOCUMENT);
        assert_eq!(stored.source.as_deref(), Some("ADF Duplex"), "an unlisted source is forgotten and reseeded");
        assert_eq!(stored.color_mode.as_deref(), Some("Gray"));
        assert_eq!(stored.resolution, Some(300));
        assert!(!snaps.is_empty());
        let messages = snaps.messages();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(messages[1].contains("200") && messages[1].contains("300"), "{messages:?}");

        // A second pass has nothing left to move.
        assert!(stored.reconcile(&device, &ProfileDefaults::DOCUMENT).is_empty());
    }

    #[test]
    fn an_unreported_list_clears_and_moves_nothing() {
        let mut stored = ScanProfile {
            device: Some("scanner".to_owned()),
            source: Some("ADF Duplex".to_owned()),
            color_mode: Some("Gray".to_owned()),
            resolution: Some(200),
            trim_margins: true,
        };
        let before = stored.clone();
        assert!(stored.reconcile(&caps(&[], &[], &[]), &ProfileDefaults::DOCUMENT).is_empty());
        assert_eq!(stored, before);
    }

    #[test]
    fn another_device_clears_the_options_and_the_same_device_elsewhere_keeps_them() {
        let mut profile = ScanProfile::default();
        profile.set_device(Some("epsonds:libusb:001:004".to_owned()));
        profile.seed_from(&feeder(), &ProfileDefaults::DOCUMENT);
        let seeded = profile.clone();

        profile.set_device(Some("epsonds:libusb:001:004".to_owned()));
        assert_eq!(profile, seeded, "re-choosing the same device is a no-op");

        profile.rebind_device("epsonds:libusb:001:009".to_owned());
        assert_eq!(profile.source, seeded.source, "a replug is not a new device");
        assert!(!profile.same_device_options(&seeded));

        profile.set_device(Some("another".to_owned()));
        assert_eq!((profile.source, profile.color_mode, profile.resolution), (None, None, None));
    }

    #[test]
    fn a_request_needs_every_part_and_can_take_its_source_from_the_caller() {
        let mut profile = ScanProfile::default();
        assert!(profile.request().is_none());
        profile.set_device(Some("scanner".to_owned()));
        profile.seed_from(&feeder(), &ProfileDefaults::DOCUMENT);
        let request = profile.request().expect("complete");
        assert_eq!((request.source.as_str(), request.mode.as_str(), request.resolution), ("ADF Duplex", "Gray", 200));
        assert_eq!(profile.request_with_source("ADF Front").expect("complete").source, "ADF Front");

        let color = profile.for_color_capture(&feeder()).expect("the device has color");
        assert!(color.is_color() && !profile.is_color());
        assert_eq!(color.resolution, profile.resolution, "only the mode changes");
        assert!(profile.for_color_capture(&caps(&["ADF"], &["Gray"], &[200])).is_none());
    }
}
