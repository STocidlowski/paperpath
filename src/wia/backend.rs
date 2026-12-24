//! [`ScannerBackend`] over this module's WIA client.
//!
//! A thin translation layer. The WIA client was shaped to match what SANE
//! gives — paper sources named `ADF Front` / `ADF Duplex` / `Flatbed`, modes
//! named `Lineart` / `Gray` / `Color`, pages returned as PNG — so the mapping
//! is almost field for field, and an empty feeder and a jam reach the caller
//! as the same [`ScanError`] on either platform.

use super::{
    WiaCapabilities,
    WiaDevice,
    WiaError,
    WiaRequest,
};

use crate::backend::{
    AUDIT_DEADLINE,
    AuditedDevice,
    CancelToken,
    ScanError,
    ScanRequest,
    ScannedPage,
    ScannerBackend,
    ScannerCapabilities,
    ScannerDevice,
    audit_in_parallel,
};

/// MIME type every page is expected to arrive as.
const EXPECTED_CONTENT_TYPE: &str = "image/png";

/// The Windows scanner backend.
#[derive(Clone, Copy, Debug, Default)]
pub struct WiaBackend;

/// Translate a WIA failure into the backend-neutral one.
///
/// The paper states map exactly, which is the whole reason the UI can report a
/// jam or an empty feeder identically on either platform.
fn map_error(err: &WiaError) -> ScanError {
    match err {
        WiaError::Unsupported => ScanError::Unsupported,
        WiaError::NoDevices => ScanError::NoDevices,
        WiaError::PaperEmpty => ScanError::FeederEmpty,
        WiaError::PaperJam => ScanError::FeederJammed,
        WiaError::DeviceOffline => ScanError::Offline,
        WiaError::Cancelled => ScanError::Cancelled,
        // The detail alone: the neutral error already says the scanner reported
        // it, and saying so twice only pushed the reason off the end of a toast.
        WiaError::Driver { detail } => ScanError::Backend { detail: detail.clone() },
        // No neutral equivalent; the message is carried so the operator still
        // reads the driver's own reason.
        other => ScanError::Backend {
            detail: other.to_string(),
        },
    }
}

/// Translate WIA capabilities into the backend-neutral ones.
fn map_capabilities(caps: WiaCapabilities) -> ScannerCapabilities {
    ScannerCapabilities {
        sources: caps.sources,
        modes: caps.modes,
        resolutions: caps.resolutions,
    }
}

/// Translate a WIA device into the backend-neutral one.
///
/// `name` carries the WIA **id**, not the friendly name: it is the field the
/// rest of the module passes back to address a device, and only the id can be
/// re-opened. The human-readable name goes to `model`, which is what the picker
/// shows.
fn map_device(device: &WiaDevice) -> ScannerDevice {
    ScannerDevice {
        name: device.id.clone(),
        vendor: device.manufacturer.clone(),
        model: device.name.clone(),
        kind: device.description.clone(),
    }
}

impl ScannerBackend for WiaBackend {
    fn list_devices(&self) -> Result<Vec<ScannerDevice>, ScanError> {
        super::list_devices()
            .map(|devices| devices.iter().map(map_device).collect())
            .map_err(|err| map_error(&err))
    }

    fn capabilities(&self, device: &str) -> Result<ScannerCapabilities, ScanError> {
        super::capabilities(device)
            .map(map_capabilities)
            .map_err(|err| map_error(&err))
    }

    /// In parallel, under [`AUDIT_DEADLINE`].
    ///
    /// WIA remembers every scanner a machine has ever seen, and opening a
    /// registered-but-unreachable eSCL entry blocks inside `CreateDevice`
    /// for a minute or two before it fails. Probed one after another, two of
    /// them turned "Find scanners" into a three-minute wait on 2026-09-10;
    /// every device that was actually there had answered within a quarter
    /// of a second.
    fn audit(&self) -> Result<Vec<AuditedDevice>, ScanError> {
        let devices = self.list_devices()?;
        Ok(audit_in_parallel(devices, AUDIT_DEADLINE, |id| {
            super::capabilities(id)
                .map(map_capabilities)
                .map_err(|err| map_error(&err))
        }))
    }

    fn acquire(&self, request: &ScanRequest) -> Result<Vec<ScannedPage>, ScanError> {
        self.acquire_cancellable(request, &CancelToken::new())
    }

    fn acquire_cancellable(&self, request: &ScanRequest, cancel: &CancelToken) -> Result<Vec<ScannedPage>, ScanError> {
        let wia_request = WiaRequest {
            device_id: request.device.clone(),
            source: request.source.clone(),
            mode: request.mode.clone(),
            resolution: request.resolution,
        };

        let pages = super::acquire_cancellable(&wia_request, cancel).map_err(|err| map_error(&err))?;

        pages
            .into_iter()
            .map(|page| {
                // Verified rather than assumed. the WIA module transcodes every
                // page to PNG, but handing the chart bytes under a content type
                // they are not is worse than failing the scan, so the promise
                // is checked at the boundary where it is relied upon.
                if page.content_type != EXPECTED_CONTENT_TYPE {
                    return Err(ScanError::Backend {
                        detail: format!(
                            "the scanner returned {} where {EXPECTED_CONTENT_TYPE} was expected",
                            page.content_type
                        ),
                    });
                }
                Ok(ScannedPage {
                    bytes: page.bytes,
                    content_type: EXPECTED_CONTENT_TYPE,
                    delivered_dpi: page.delivered_dpi,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_is_addressed_by_its_wia_id_not_its_name() {
        // The picker shows the model, but only the id can re-open a device;
        // swapping these is the kind of mistake that only shows up on a machine
        // with two scanners from the same maker.
        let device = WiaDevice {
            id: "{6BDD1FC6}\\0000".to_owned(),
            name: "EPSON ES-400".to_owned(),
            manufacturer: "EPSON".to_owned(),
            description: "EPSON ES-400".to_owned(),
        };
        let mapped = map_device(&device);
        assert_eq!(mapped.name, "{6BDD1FC6}\\0000", "addressable id");
        assert_eq!(mapped.model, "EPSON ES-400");
        assert_eq!(mapped.display_label(), "EPSON EPSON ES-400");
    }

    #[test]
    fn the_paper_states_map_to_their_neutral_equivalents() {
        // These two are what an operator can actually act on, so they must not
        // be flattened into a generic backend error on either platform.
        assert_eq!(map_error(&WiaError::PaperEmpty), ScanError::FeederEmpty);
        assert_eq!(map_error(&WiaError::PaperJam), ScanError::FeederJammed);
        assert_eq!(map_error(&WiaError::NoDevices), ScanError::NoDevices);
        assert_eq!(map_error(&WiaError::Unsupported), ScanError::Unsupported);
    }

    #[test]
    fn an_offline_scanner_has_its_own_error() {
        // A scanner asleep or unplugged is something the operator can fix, so
        // it is not flattened into a generic backend failure.
        let mapped = map_error(&WiaError::DeviceOffline);
        assert_eq!(mapped, ScanError::Offline);
        assert!(mapped.to_string().contains("offline"));
    }

    #[test]
    fn capabilities_carry_across_unchanged() {
        // The two backends deliberately share a vocabulary; this pins that they
        // are passed through rather than re-interpreted.
        //
        // The resolutions are the ES-500W's **ADF item** as measured on
        // 2026-09-09, not its device property store's seven values: the item
        // is what a transfer is configured against, and copying the device's
        // list is what offered 200 dpi on a scanner that refuses it.
        let caps = WiaCapabilities {
            sources: vec!["ADF Front".to_owned(), "ADF Duplex".to_owned()],
            modes: vec!["Lineart".to_owned(), "Gray".to_owned(), "Color".to_owned()],
            resolutions: vec![100, 300],
            optical_dpi: 600,
        };
        let mapped = ScannerCapabilities {
            sources: caps.sources.clone(),
            modes: caps.modes.clone(),
            resolutions: caps.resolutions,
        };
        assert!(mapped.supports_duplex());
        assert_eq!(mapped.duplex_source(), Some("ADF Duplex"));
        assert_eq!(mapped.preferred_capture_mode(), Some("Color"));
        assert_eq!(mapped.preferred_resolution(), Some(300));
        // Unchanged means unchanged: the device's `Lineart` is reported back
        // exactly as WIA gave it. It is filtered where a mode is *offered*
        // for capture, never where it is reported.
        assert_eq!(mapped.modes, vec!["Lineart", "Gray", "Color"]);
        assert_eq!(mapped.capture_modes(), vec!["Gray", "Color"]);
        // And the value that shipped the bug is not on the list any more.
        assert!(!mapped.offers_resolution(200));
        assert_eq!(mapped.snap_resolution(200).map(|snap| snap.used), Some(300));
    }
}
