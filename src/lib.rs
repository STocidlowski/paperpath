#![doc = include_str!("../README.md")]
#![cfg_attr(docsrs, feature(doc_cfg))]
// The image code explains itself against its private tuning constants.
#![allow(rustdoc::private_intra_doc_links)]

pub mod backend;
pub mod capture;
pub mod dpi;
pub mod image_ops;
#[cfg(feature = "license")]
pub mod license;
mod orientation;
pub mod profile;
#[cfg(not(target_arch = "wasm32"))]
pub mod sane;
// The generated TWAIN structure layouts (and their compile-time size checks)
// are the 64-bit ones.
#[cfg(target_pointer_width = "64")]
pub mod twain;
pub mod wia;
// Threads, so not on wasm.
#[cfg(not(target_arch = "wasm32"))]
pub mod worker;

pub use backend::{
    AuditedDevice,
    Background,
    ScanError,
    ScanRequest,
    ScannedPage,
    ScannerBackend,
    ScannerCapabilities,
    ScannerDevice,
    UnavailableBackend,
};
#[cfg(not(target_arch = "wasm32"))]
pub use sane::SaneCliBackend;
#[cfg(target_pointer_width = "64")]
pub use twain::TwainBackend;
pub use wia::WiaBackend;

/// The backend most scanners answer on this platform: [`WiaBackend`] on
/// Windows, [`SaneCliBackend`] on other native targets, and
/// [`UnavailableBackend`] on wasm.
///
/// On Windows a scanner whose WIA driver is missing or broken may still have a
/// working TWAIN one; see [`backends`].
#[must_use]
pub fn default_backend() -> Box<dyn ScannerBackend + Send + Sync> {
    #[cfg(windows)]
    {
        Box::new(WiaBackend)
    }
    #[cfg(all(not(windows), not(target_arch = "wasm32")))]
    {
        Box::new(SaneCliBackend::default())
    }
    #[cfg(target_arch = "wasm32")]
    {
        Box::new(UnavailableBackend)
    }
}

/// Every backend that can run on this platform, each with a short name, the
/// default one first.
///
/// A device name is only meaningful to the backend that listed it, so keep the
/// pairing: list with one backend, scan with the same one.
#[must_use]
pub fn backends() -> Vec<(&'static str, Box<dyn ScannerBackend + Send + Sync>)> {
    #[cfg(all(windows, target_pointer_width = "64"))]
    {
        vec![("wia", Box::new(WiaBackend)), ("twain", Box::new(TwainBackend))]
    }
    #[cfg(all(windows, not(target_pointer_width = "64")))]
    {
        vec![("wia", Box::new(WiaBackend))]
    }
    #[cfg(all(not(windows), not(target_arch = "wasm32")))]
    {
        vec![("sane", Box::new(SaneCliBackend::default()))]
    }
    #[cfg(target_arch = "wasm32")]
    {
        Vec::new()
    }
}
