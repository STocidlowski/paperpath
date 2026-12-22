//! PDF417 decoding for identity documents, feeding [`super::aamva`].
//!
//! Bridges a scanned page to a parsed license record: locate the PDF417
//! symbol, pull its payload out, and hand the **bytes** to the AAMVA parser.
//!
//! ## The pipeline is measured, not guessed
//!
//! Against a real laminated license on an Epson `ES-500W`:
//!
//! | Capture | Decode |
//! |---|---|
//! | 300 dpi native, color | fail |
//! | 300 dpi native, grayscale | fail |
//! | **300 dpi then 2x Lanczos upscale** | **success — 574 bytes, valid** |
//! | 600 dpi native (same pixel count) | fail |
//!
//! Rows three and four have all but identical dimensions and opposite
//! outcomes, so this is not "the symbol is too small in a large frame". At 600
//! dpi the scanner resolves the lamination texture, holographic overlay, and
//! security microprinting sitting *on top of* the barcode, and that
//! high-frequency interference defeats the binarizer. Interpolating a 300 dpi
//! capture low-passes the noise away while handing the decoder sub-pixel module
//! edges.
//!
//! So [`read_license_oriented`] tries the upscale **first** and falls back to the
//! original only if that misses — the opposite of the intuitive ordering, and
//! the reason it is spelled out here.
//!
//! ## Raw bytes before text
//!
//! AAMVA delimits its fields with `LF`, `RS` and `CR`. A decoder's text form
//! can normalise or drop those, which silently collapses the record into one
//! unparseable line. [`Pdf417Payload`] therefore keeps both representations and
//! [`Pdf417Payload::to_aamva`] tries the raw bytes first, falling back to the
//! text only when the raw form carries no valid header. The AAMVA header check
//! is what arbitrates, so no guessing is involved.
//!
//! ## Cost
//!
//! `rxing` is pulled in with `default-features = false` and only `pdf417` plus
//! `decoders`. Its `image` feature is deliberately **not** enabled: that turns
//! on the `image` crate's default features, which drags in `ravif`, `simba` and
//! `system-deps` and downgrades this workspace's `tiff` and `zune-jpeg`. The
//! luminance buffer is built here instead, from the grayscale conversion this
//! module already needed.

use image::DynamicImage;
use rxing::{
    BinaryBitmap,
    DecodeHints,
    Luma8LuminanceSource,
    RXingResultMetadataType,
    RXingResultMetadataValue,
    Reader as _,
    common::HybridBinarizer,
    pdf417::PDF417Reader,
};
use thiserror::Error;

use super::aamva::{
    self,
    AamvaError,
    AamvaRecord,
};
use crate::image_ops::{
    self,
    Orientation,
};

/// Why a license could not be read from an image.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum BarcodeError {
    /// No PDF417 symbol was located.
    #[error("no barcode was found — make sure the back of the card was scanned")]
    NotFound,
    /// A symbol was located but could not be decoded.
    #[error("the barcode could not be read: {detail}")]
    Decode {
        /// Decoder diagnostic. Structural only; it never contains payload text.
        detail: String,
    },
    /// A barcode decoded, but it is not an AAMVA identity document.
    #[error("that barcode is not a driver's license: {0}")]
    NotLicense(#[from] AamvaError),
    /// The image dimensions could not be expressed for the decoder.
    #[error("the image could not be prepared for barcode decoding")]
    BadImage,
}

/// Both representations of a decoded PDF417 payload.
///
/// Kept together because which one is usable depends on how the decoder handled
/// the control characters, and only an AAMVA header check can tell.
#[derive(Clone, PartialEq, Eq)]
pub struct Pdf417Payload {
    /// The decoder's text rendering of the payload.
    pub text: String,
    /// The decoder's raw byte output, when it produced any.
    pub raw: Vec<u8>,
}

// Written by hand: a license payload is a person's identity, so `{:?}` prints
// how long it is and nothing of what it says.
impl std::fmt::Debug for Pdf417Payload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pdf417Payload")
            .field("text", &format_args!("<{} chars>", self.text.chars().count()))
            .field("raw", &format_args!("<{} bytes>", self.raw.len()))
            .finish()
    }
}

impl Pdf417Payload {
    /// Interpret the payload as an AAMVA record.
    ///
    /// Tries the raw bytes first, then the text. The AAMVA header validation
    /// decides which representation survived intact, so this is a check rather
    /// than a preference.
    ///
    /// # Errors
    /// [`BarcodeError::NotLicense`] when neither representation carries a valid
    /// AAMVA record.
    pub fn to_aamva(&self) -> Result<AamvaRecord, BarcodeError> {
        if !self.raw.is_empty()
            && let Ok(record) = aamva::parse(&self.raw)
        {
            return Ok(record);
        }
        aamva::parse(self.text.as_bytes()).map_err(BarcodeError::NotLicense)
    }
}

/// Decode a PDF417 symbol from an 8-bit grayscale buffer, also saying which way
/// up the symbol was: the quarter turn that would make the image it was read
/// from upright.
///
/// `luma` must be exactly `width * height` bytes.
///
/// The reader tries a symbol at all four quarter turns by itself and reports
/// the one that decoded (measured 2026-12-22 on a generated symbol turned each
/// way), so a card fed upside down or sideways reads at no extra cost, and the
/// read is evidence of how the card went in.
///
/// # Errors
/// [`BarcodeError::BadImage`] when the buffer does not match its dimensions,
/// [`BarcodeError::NotFound`] when no symbol is located, and
/// [`BarcodeError::Decode`] when one is located but cannot be read.
pub fn decode_pdf417_oriented(
    luma: Vec<u8>,
    width: u32,
    height: u32,
) -> Result<(Pdf417Payload, Orientation), BarcodeError> {
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .ok_or(BarcodeError::BadImage)?;
    if luma.len() != expected || expected == 0 {
        return Err(BarcodeError::BadImage);
    }

    let source = Luma8LuminanceSource::new(luma, width, height).map_err(|_| BarcodeError::BadImage)?;
    let mut bitmap = BinaryBitmap::new(HybridBinarizer::new(source));

    // Accuracy over speed: a card scan happens once and takes seconds
    // already, so there is no reason to make the decoder hurry.
    let hints = DecodeHints {
        TryHarder: Some(true),
        ..DecodeHints::default()
    };

    match PDF417Reader.decode_with_hints(&mut bitmap, &hints) {
        Ok(result) => {
            let turn = match result
                .getRXingResultMetadata()
                .get(&RXingResultMetadataType::ORIENTATION)
            {
                // The reader says how far clockwise the symbol sits from
                // upright; the turn that undoes it is the same again the
                // other way.
                Some(RXingResultMetadataValue::Orientation(90)) => Orientation::Anticlockwise90,
                Some(RXingResultMetadataValue::Orientation(180)) => Orientation::UpsideDown,
                Some(RXingResultMetadataValue::Orientation(270)) => Orientation::Clockwise90,
                _ => Orientation::Upright,
            };
            Ok((
                Pdf417Payload {
                    text: result.getText().to_owned(),
                    raw: result.getRawBytes().to_vec(),
                },
                turn,
            ))
        }
        // "Not found" is the ordinary case for a page with no barcode on it
        // (the blank side of a duplex pass, a plain document) and must not
        // read to the operator as a malfunction. Matched on the variant, so a
        // reworded message cannot turn every blank side into a decoder error.
        Err(rxing::Exceptions::NotFoundException(_)) => Err(BarcodeError::NotFound),
        Err(err) => Err(BarcodeError::Decode {
            detail: err.to_string(),
        }),
    }
}

/// Of two failures to read one page, the one that says more: anything
/// outranks "no barcode found", and otherwise the later one stands.
fn more_specific(earlier: BarcodeError, later: BarcodeError) -> BarcodeError {
    if later == BarcodeError::NotFound { earlier } else { later }
}

/// Read a driver's license or identity card from a scanned page, also saying
/// which way up the card was: the quarter turn that would make the side the
/// barcode was read from upright ([`decode_pdf417_oriented`]).
///
/// The caller passes the page as its capture trimmed it (`prepare_pages` in
/// the parent module, by whichever backing rule applied); this does not crop,
/// because the trimming decision belongs with the capture that knows whether
/// trimming was wanted.
///
/// When the two attempts (upscaled, then as captured) fail differently, the
/// more specific failure is the one reported: a symbol that decoded but is not
/// a license outranks "no barcode found" from the other attempt.
///
/// # Errors
/// [`BarcodeError::NotFound`] when the page carries no readable PDF417,
/// [`BarcodeError::NotLicense`] when a barcode decodes but is not an AAMVA
/// record, or [`BarcodeError::Decode`] for a decoder failure.
pub fn read_license_oriented(image: &DynamicImage) -> Result<(AamvaRecord, Orientation), BarcodeError> {
    // Upscale first — see the module docs. This ordering is measured, and the
    // intuitive one (native first, upscale as rescue) reads more cards wrong.
    let upscaled = image_ops::upscale_2x(image);

    let mut last = BarcodeError::NotFound;
    for candidate in [&upscaled, image] {
        let luma = candidate.to_luma8();
        let (width, height) = (luma.width(), luma.height());
        match decode_pdf417_oriented(luma.into_raw(), width, height) {
            Ok((payload, turn)) => match payload.to_aamva() {
                Ok(record) => return Ok((record, turn)),
                Err(err) => last = more_specific(last, err),
            },
            Err(err) => last = more_specific(last, err),
        }
    }
    Err(last)
}

/// A generated license barcode, for this module's tests and for the capture
/// tests in the parent module. No real card is in it.
#[cfg(test)]
pub mod fixtures {
    use image::{
        DynamicImage,
        GrayImage,
        Luma,
    };
    use rxing::{
        BarcodeFormat,
        MultiFormatWriter,
        Writer as _,
    };

    /// White margin around the encoded symbol. PDF417 detection needs a quiet
    /// zone; without one the locator finds nothing even on a perfect symbol.
    const QUIET_ZONE: u32 = 24;

    /// Render a payload as a real PDF417 symbol and return it as a grayscale
    /// image, so the tests exercise the actual decoder rather than a mock.
    pub fn encode_pdf417(payload: &str) -> DynamicImage {
        let matrix = MultiFormatWriter
            .encode(payload, &BarcodeFormat::PDF_417, 900, 300)
            .expect("the synthetic payload must encode");

        let width = matrix.width() + QUIET_ZONE * 2;
        let height = matrix.height() + QUIET_ZONE * 2;
        let mut image = GrayImage::from_pixel(width, height, Luma([255]));
        for y in 0..matrix.height() {
            for x in 0..matrix.width() {
                if matrix.get(x, y) {
                    image.put_pixel(x + QUIET_ZONE, y + QUIET_ZONE, Luma([0]));
                }
            }
        }
        DynamicImage::ImageLuma8(image)
    }

    /// A synthetic AAMVA payload. Invented data throughout — no real license
    /// content appears in this file.
    pub fn synthetic_license() -> String {
        let body = "DLDCSSAMPLE\nDACALEX\nDADRIVER\nDBB01311980\nDBA08242029\n\
                    DBC2\nDAG100 EXAMPLE ST\nDAISPRINGFIELD\nDAJNY\nDAK120010000\n\
                    DAQT64235789\nDCGUSA\n\r";
        let header = "@\n\u{1e}\rANSI 636000090001";
        let offset = header.len() + 10;
        format!("{header}DL{offset:04}{:04}{body}", body.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::fixtures::{
        encode_pdf417,
        synthetic_license,
    };
    use image::{
        GrayImage,
        Luma,
    };

    #[test]
    fn a_specific_failure_outranks_no_barcode_found() {
        let not_license = BarcodeError::Decode {
            detail: "checksum".to_owned(),
        };
        assert_eq!(more_specific(not_license.clone(), BarcodeError::NotFound), not_license);
        assert_eq!(more_specific(BarcodeError::NotFound, not_license.clone()), not_license);
        assert_eq!(more_specific(BarcodeError::NotFound, BarcodeError::NotFound), BarcodeError::NotFound);
        assert_eq!(more_specific(not_license, BarcodeError::BadImage), BarcodeError::BadImage);
    }

    #[test]
    fn a_license_reads_whichever_way_up_it_went_in_and_says_which() {
        let upright = encode_pdf417(&synthetic_license());
        for (fed, turn) in [
            (Orientation::Upright, Orientation::Upright),
            (Orientation::Clockwise90, Orientation::Anticlockwise90),
            (Orientation::UpsideDown, Orientation::UpsideDown),
            (Orientation::Anticlockwise90, Orientation::Clockwise90),
        ] {
            let as_fed = image_ops::rotate(&upright, fed);
            let (record, said) = read_license_oriented(&as_fed).expect("reads at every quarter turn");
            assert!(!record.is_empty(), "{fed:?}");
            assert_eq!(said, turn, "{fed:?}");
            // Applying the turn it names puts the card the right way up.
            let (_, after) = read_license_oriented(&image_ops::rotate(&as_fed, said)).expect("still reads");
            assert_eq!(after, Orientation::Upright, "{fed:?}");
        }
    }

    #[test]
    fn the_control_characters_survive_a_full_encode_decode_round_trip() {
        // This is the claim the whole module rests on: LF/RS/CR delimit every
        // AAMVA field, and a decoder that normalises them away yields a record
        // with zero parseable elements.
        let payload = synthetic_license();
        let image = encode_pdf417(&payload);

        let luma = image.to_luma8();
        let (width, height) = (luma.width(), luma.height());
        let (decoded, _) = decode_pdf417_oriented(luma.into_raw(), width, height).expect("the symbol must decode");

        let usable = if aamva::parse(&decoded.raw).is_ok() {
            decoded.raw.clone()
        } else {
            decoded.text.as_bytes().to_vec()
        };
        assert!(
            usable.contains(&0x0A),
            "the element separator (LF) must survive decoding"
        );
    }

    #[test]
    fn a_synthetic_license_decodes_into_parsed_demographics() {
        let image = encode_pdf417(&synthetic_license());
        let (record, _) = read_license_oriented(&image).expect("the synthetic license must read");

        assert_eq!(record.family_name(), Some("SAMPLE"));
        assert_eq!(record.given_name(), Some("ALEX"));
        assert_eq!(record.document_number(), Some("T64235789"));
        assert_eq!(record.jurisdiction(), Some("NY"));
        assert_eq!(record.date_of_birth(), chrono::NaiveDate::from_ymd_opt(1980, 1, 31));
    }

    #[test]
    fn a_barcode_that_is_not_a_license_is_reported_as_such() {
        // A shipping label or loyalty card: decodes fine, is not an identity
        // document. The operator needs to be told which of the two happened.
        let image = encode_pdf417("JUST SOME ORDINARY PAYLOAD TEXT");
        let error = read_license_oriented(&image).expect_err("this is not a license");
        assert!(
            matches!(error, BarcodeError::NotLicense(_)),
            "expected NotLicense, got {error:?}"
        );
        // Display, not Debug — this reaches a person.
        assert!(error.to_string().contains("not a driver's license"));
    }

    #[test]
    fn a_blank_page_reports_not_found_rather_than_a_malfunction() {
        // The blank back of a duplex pass is the ordinary case, not an error
        // worth alarming the operator about.
        let blank = DynamicImage::ImageLuma8(GrayImage::from_pixel(400, 300, Luma([255])));
        assert_eq!(read_license_oriented(&blank), Err(BarcodeError::NotFound));
    }

    #[test]
    fn a_mismatched_buffer_is_rejected_before_the_decoder_sees_it() {
        assert_eq!(decode_pdf417_oriented(vec![255; 10], 40, 30), Err(BarcodeError::BadImage));
        assert_eq!(decode_pdf417_oriented(Vec::new(), 0, 0), Err(BarcodeError::BadImage));
    }

    #[test]
    fn raw_bytes_are_preferred_over_text_when_both_are_present() {
        // Text carries a valid record; raw carries a different valid record.
        // The raw form must win, because it is the one that cannot have been
        // stripped of its delimiters.
        let raw_record = synthetic_license().replace("SAMPLE", "RAWNAME");
        let payload = Pdf417Payload {
            text: synthetic_license(),
            raw: raw_record.into_bytes(),
        };
        let record = payload.to_aamva().expect("the raw form parses");
        assert_eq!(record.family_name(), Some("RAWNAME"));
    }

    #[test]
    fn text_is_used_when_the_raw_form_is_unusable() {
        let payload = Pdf417Payload {
            text: synthetic_license(),
            raw: b"not an aamva record".to_vec(),
        };
        let record = payload.to_aamva().expect("the text form parses");
        assert_eq!(record.family_name(), Some("SAMPLE"));
    }
}
