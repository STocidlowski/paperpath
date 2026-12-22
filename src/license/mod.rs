//! Read a driver's license or identity card: the PDF417 barcode on its back,
//! and the AAMVA record inside it.
//!
//! Behind the `license` feature, which brings in a barcode decoder.
//!
//! [`read_license_oriented`] takes a scanned side and answers with the parsed
//! [`AamvaRecord`] and the quarter turn that would put that side upright: the
//! decoder reads a symbol whichever way up the card went in, so a successful
//! read is also evidence of how it was fed. [`crate::capture`] uses that to
//! store both sides of a card upright.
//!
//! A record is personal data from end to end. Nothing here logs a value, and
//! `{:?}` on a record or a payload prints counts, not contents.

pub mod aamva;
pub mod barcode;

pub use aamva::{
    AamvaError,
    AamvaRecord,
    DocumentSex,
};
pub use barcode::{
    BarcodeError,
    Pdf417Payload,
    decode_pdf417_oriented,
    read_license_oriented,
};
