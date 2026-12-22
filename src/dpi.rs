//! The resolution an encoded page says it was captured at.
//!
//! Scanners do not always deliver the resolution they were asked for, and a
//! page whose pixel count and density disagree prints at the wrong size. Each
//! backend therefore reports [`ScannedPage::delivered_dpi`](crate::ScannedPage)
//! and this is one of the places it comes from: the image's own header.

/// Inches per metre, times 10 000: `dpi = pixels_per_metre * 254 / 10_000`.
const PER_METRE_TO_PER_INCH_NUMERATOR: u64 = 254;
/// The denominator of [`PER_METRE_TO_PER_INCH_NUMERATOR`].
const PER_METRE_TO_PER_INCH_DENOMINATOR: u64 = 10_000;

/// The resolution an encoded page **says** it was captured at, read from its
/// header, in dots per inch — or `None` when it says nothing.
///
/// Reads two fields and decodes no pixels:
///
/// * PNG: the `pHYs` chunk, when its unit is the metre (`1`). `scanimage` writes one; the `image`
///   crate's encoder does not, so a page re-encoded with it carries none.
/// * BMP: `biXPelsPerMeter` in the `BITMAPINFOHEADER` (file offset 38), which is what a WIA
///   transfer hands back before it is transcoded.
///
/// The horizontal density is returned. Zero, a missing chunk, an aspect-only
/// `pHYs` (unit `0`) and anything truncated all answer `None` — "not said",
/// which a caller must not read as "wrong". Non-generic and allocation-free,
/// like every entry point here, so it is cheap to call
/// on every page before anything else touches it.
#[must_use]
pub fn header_dpi(bytes: &[u8]) -> Option<u32> {
    if bytes.starts_with(PNG_SIGNATURE) {
        png_phys_dpi(bytes)
    } else if bytes.starts_with(b"BM") {
        bmp_dpi(bytes)
    } else {
        None
    }
}

/// The eight bytes every PNG starts with.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Walk a PNG's chunks up to the image data for a metre-unit `pHYs`.
fn png_phys_dpi(bytes: &[u8]) -> Option<u32> {
    let mut at = PNG_SIGNATURE.len();
    loop {
        let length = usize::try_from(be_u32(bytes.get(at..at.checked_add(4)?)?)?).ok()?;
        let kind = bytes.get(at.checked_add(4)?..at.checked_add(8)?)?;
        let data_start = at.checked_add(8)?;
        let data = bytes.get(data_start..data_start.checked_add(length)?)?;
        match kind {
            b"pHYs" => {
                let x = be_u32(data.get(0..4)?)?;
                let unit = *data.get(8)?;
                return (unit == 1).then(|| per_metre_to_dpi(x)).flatten();
            }
            // `pHYs` must come before the image data, so there is no point
            // reading past it.
            b"IDAT" | b"IEND" => return None,
            _ => {}
        }
        // Length, type, data and CRC.
        at = data_start.checked_add(length)?.checked_add(4)?;
    }
}

/// A BMP's `biXPelsPerMeter`, when its info header is long enough to hold one.
fn bmp_dpi(bytes: &[u8]) -> Option<u32> {
    let info_size = le_u32(bytes.get(14..18)?)?;
    if info_size < 40 {
        // A `BITMAPCOREHEADER` has no density field.
        return None;
    }
    let x = i32::from_le_bytes(bytes.get(38..42)?.try_into().ok()?);
    per_metre_to_dpi(u32::try_from(x).ok()?)
}

/// Pixels per metre as whole dots per inch, rounded; `None` for zero.
fn per_metre_to_dpi(per_metre: u32) -> Option<u32> {
    if per_metre == 0 {
        return None;
    }
    let scaled = u64::from(per_metre).checked_mul(PER_METRE_TO_PER_INCH_NUMERATOR)?;
    let rounded = scaled.checked_add(PER_METRE_TO_PER_INCH_DENOMINATOR / 2)? / PER_METRE_TO_PER_INCH_DENOMINATOR;
    u32::try_from(rounded).ok().filter(|dpi| *dpi > 0)
}

/// A big-endian `u32` from exactly four bytes.
fn be_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

/// A little-endian `u32` from exactly four bytes.
fn le_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

#[cfg(test)]
mod header_dpi_tests {
    use super::*;

    /// A PNG whose only chunks are `IHDR`, optionally `pHYs`, and `IEND`. The
    /// CRCs are zero: the reader does not check them, and the test is about
    /// where it looks, not whether a decoder would accept the file.
    fn png_with_phys(phys: Option<(u32, u32, u8)>) -> Vec<u8> {
        fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0; 4]);
        }
        let mut out = PNG_SIGNATURE.to_vec();
        chunk(&mut out, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0]);
        if let Some((x, y, unit)) = phys {
            let mut data = x.to_be_bytes().to_vec();
            data.extend_from_slice(&y.to_be_bytes());
            data.push(unit);
            chunk(&mut out, b"pHYs", &data);
        }
        chunk(&mut out, b"IDAT", &[]);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    /// A BMP header with `biXPelsPerMeter` = `x` and nothing after it.
    fn bmp_with_density(x: i32) -> Vec<u8> {
        let mut out = vec![0_u8; 54];
        out[0] = b'B';
        out[1] = b'M';
        out[14..18].copy_from_slice(&40_u32.to_le_bytes());
        out[38..42].copy_from_slice(&x.to_le_bytes());
        out[42..46].copy_from_slice(&x.to_le_bytes());
        out
    }

    #[test]
    fn a_png_says_its_dpi_through_phys() {
        // 7874 and 11811 pixels per metre are what 200 and 300 dpi round to.
        assert_eq!(header_dpi(&png_with_phys(Some((7874, 7874, 1)))), Some(200));
        assert_eq!(header_dpi(&png_with_phys(Some((11811, 11811, 1)))), Some(300));
        assert_eq!(header_dpi(&png_with_phys(Some((23622, 23622, 1)))), Some(600));
    }

    #[test]
    fn a_png_that_says_nothing_is_unknown_not_wrong() {
        assert_eq!(header_dpi(&png_with_phys(None)), None, "no pHYs");
        assert_eq!(header_dpi(&png_with_phys(Some((1, 1, 0)))), None, "aspect ratio only");
        assert_eq!(header_dpi(&png_with_phys(Some((0, 0, 1)))), None, "zero");
    }

    #[test]
    fn a_bmp_says_its_dpi_through_its_info_header() {
        assert_eq!(header_dpi(&bmp_with_density(11811)), Some(300));
        assert_eq!(header_dpi(&bmp_with_density(0)), None);
        assert_eq!(header_dpi(&bmp_with_density(-5)), None);
        assert_eq!(header_dpi(&bmp_with_density(11811)[..30]), None, "truncated");
    }

    #[test]
    fn anything_else_is_unknown() {
        assert_eq!(header_dpi(b""), None);
        assert_eq!(header_dpi(b"\xff\xd8\xff\xe0 a jpeg"), None);
        let mut truncated = png_with_phys(Some((11811, 11811, 1)));
        truncated.truncate(30);
        assert_eq!(header_dpi(&truncated), None);
    }
}
