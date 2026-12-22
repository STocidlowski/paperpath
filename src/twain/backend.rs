//! [`ScannerBackend`] over this module's TWAIN client.
//!
//! The same thin translation [`crate::wia::WiaBackend`] is: TWAIN's types were
//! shaped to match the shared vocabulary, so the mapping is field for field.

use super::{
    TwainCapabilities,
    TwainDevice,
    TwainError,
    TwainRequest,
};
use crate::backend::{
    AUDIT_DEADLINE,
    AuditedDevice,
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

/// The TWAIN scanner backend. Windows only; elsewhere every call answers
/// [`ScanError::Unsupported`].
///
/// Device names are [`TwainDevice::id`]s — the driver's product name — and are
/// only meaningful to this backend.
#[derive(Clone, Copy, Debug, Default)]
pub struct TwainBackend;

/// Translate a TWAIN failure into the backend-neutral one.
fn map_error(err: &TwainError) -> ScanError {
    match err {
        TwainError::Unsupported => ScanError::Unsupported,
        TwainError::NoDevices => ScanError::NoDevices,
        TwainError::PaperEmpty => ScanError::FeederEmpty,
        TwainError::PaperJam => ScanError::FeederJammed,
        TwainError::DeviceOffline => ScanError::Offline,
        other => ScanError::Backend {
            detail: other.to_string(),
        },
    }
}

/// Translate TWAIN capabilities into the backend-neutral ones.
fn map_capabilities(caps: TwainCapabilities) -> ScannerCapabilities {
    ScannerCapabilities {
        sources: caps.sources,
        modes: caps.modes,
        resolutions: caps.resolutions,
    }
}

/// Translate a TWAIN source into the backend-neutral device. `name` carries
/// the id, the only field that can be passed back.
fn map_device(device: &TwainDevice) -> ScannerDevice {
    ScannerDevice {
        name: device.id.clone(),
        vendor: device.manufacturer.clone(),
        model: device.name.clone(),
        kind: device.description.clone(),
    }
}

impl ScannerBackend for TwainBackend {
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

    /// Under [`AUDIT_DEADLINE`]: opening a source whose hardware is absent can
    /// block inside the driver. The DSM is process-global, so the probes run
    /// one at a time behind this module's own lock whatever the thread count.
    fn audit(&self) -> Result<Vec<AuditedDevice>, ScanError> {
        let devices = self.list_devices()?;
        Ok(audit_in_parallel(devices, AUDIT_DEADLINE, |id| {
            super::capabilities(id)
                .map(map_capabilities)
                .map_err(|err| map_error(&err))
        }))
    }

    fn acquire(&self, request: &ScanRequest) -> Result<Vec<ScannedPage>, ScanError> {
        let twain_request = TwainRequest {
            device_id: request.device.clone(),
            source: request.source.clone(),
            mode: request.mode.clone(),
            resolution: request.resolution,
        };
        let pages = super::acquire(&twain_request).map_err(|err| map_error(&err))?;
        pages
            .into_iter()
            .map(|page| {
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
    fn the_operator_actionable_states_keep_their_names() {
        assert_eq!(map_error(&TwainError::PaperEmpty), ScanError::FeederEmpty);
        assert_eq!(map_error(&TwainError::PaperJam), ScanError::FeederJammed);
        assert_eq!(map_error(&TwainError::NoDevices), ScanError::NoDevices);
        assert_eq!(map_error(&TwainError::Unsupported), ScanError::Unsupported);
        assert_eq!(map_error(&TwainError::DeviceOffline), ScanError::Offline);
    }

    #[test]
    fn a_source_is_addressed_by_its_id() {
        let mapped = map_device(&TwainDevice {
            id: "NS690GT".to_owned(),
            name: "nScan 690gt".to_owned(),
            manufacturer: "Ambir".to_owned(),
            description: "Scanner".to_owned(),
        });
        assert_eq!(mapped.name, "NS690GT");
        assert_eq!(mapped.model, "nScan 690gt");
    }

    #[cfg(not(windows))]
    #[test]
    fn off_windows_it_answers_unsupported() {
        assert_eq!(TwainBackend.list_devices(), Err(ScanError::Unsupported));
    }
}
