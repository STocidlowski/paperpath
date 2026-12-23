//! Reading images that did not come from a scanner (a phone photo, a file,
//! a rendered page) and encoding a page for filing.

use std::io::Cursor;

use image::{
    DynamicImage,
    ImageDecoder,
    ImageReader,
    imageops::FilterType,
    metadata::Orientation as ExifOrientation,
};
#[cfg(test)]
use image::{
    GrayImage,
    ImageFormat,
    Luma,
    RgbImage,
};

use super::{
    DEFAULT_TOLERANCE,
    ImageOpError,
    JPEG_FALLBACK_ABOVE_BYTES,
    JPEG_QUALITY,
    STEP,
    content_bounds_every,
    decode,
    encode_jpeg,
    encode_png,
};
#[cfg(test)]
use super::{
    BakedEncoding,
    Orientation,
    bake_page,
    content_bounds,
};

/// Trim an image to its ink and fit it in a box, as a gray PNG: for a mark
/// that is to be placed on a page, such as a signature or a stamp.
///
/// Decode, flatten any alpha onto white, trim to the ink, shrink to fit inside
/// `max_width` x `max_height` (downscale only, aspect kept), convert to 8-bit
/// gray and encode as PNG.
///
/// Returns `Ok(None)` when the image has no ink at [`DEFAULT_TOLERANCE`], and
/// otherwise the PNG with its pixel width and height.
///
/// # Errors
/// [`ImageOpError::Decode`] for bytes that are not a supported image and
/// [`ImageOpError::Encode`] when the PNG encoder fails.
pub fn ink_to_gray_png(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
) -> Result<Option<(Vec<u8>, u32, u32)>, ImageOpError> {
    let flat = flatten_on_white(&decode(bytes)?);
    // Every pixel, not the page lattice: a mark is small, and a thin stroke
    // between the lattice's rows would otherwise be cropped off.
    let Some((x, y, width, height)) = content_bounds_every(&flat, DEFAULT_TOLERANCE, 1) else {
        return Ok(None);
    };
    let trimmed = flat.crop_imm(x, y, width, height);
    let (max_width, max_height) = (max_width.max(1), max_height.max(1));
    let fitted = if trimmed.width() <= max_width && trimmed.height() <= max_height {
        trimmed
    } else {
        trimmed.thumbnail(max_width, max_height)
    };
    let grey = DynamicImage::ImageLuma8(fitted.to_luma8());
    let png = encode_png(&grey)?;
    Ok(Some((png, grey.width(), grey.height())))
}

/// How far apart a pixel's strongest and weakest channel must be for the
/// pixel to count as coloured. Generous: renderer anti-aliasing leaves faint
/// fringes on black text that are not colour content.
const COLOUR_SPREAD: u8 = 32;

/// Coloured samples per thousand above which a page is treated as colour.
/// One in a thousand ignores a stray speck and still catches a coloured
/// logo, stamp or highlighter mark.
const COLOUR_PER_MILLE: usize = 1;

/// A decoded image turned upright by its own EXIF orientation.
#[derive(Clone, Debug)]
pub struct OrientedImage {
    /// The pixels, upright.
    pub image: DynamicImage,
    /// Whether EXIF asked for any transform. A photo whose stored pixels are
    /// not upright cannot be filed byte-for-byte.
    pub exif_transformed: bool,
}

/// What an image header says, read without decoding the pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageProbe {
    /// Stored width, before any EXIF transform.
    pub width: u32,
    /// Stored height, before any EXIF transform.
    pub height: u32,
    /// Whether EXIF asks for a transform.
    pub exif_transformed: bool,
}

/// How [`encode_rendered_page`] encoded a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageEncoding {
    /// Eight-bit grayscale PNG: the page had no colour.
    GrayPng,
    /// Eight-bit RGB PNG: the page had colour.
    RgbPng,
    /// Grayscale JPEG: no colour, and photographic enough that the PNG was
    /// over [`JPEG_FALLBACK_ABOVE_BYTES`] and the JPEG came out smaller.
    GrayJpeg,
    /// RGB JPEG: as [`Self::GrayJpeg`], for a page with colour.
    RgbJpeg,
}

impl PageEncoding {
    /// Whether the bytes are a JPEG, so the bundle manifest names the
    /// encoding that was kept.
    #[must_use]
    pub const fn is_jpeg(self) -> bool {
        matches!(self, Self::GrayJpeg | Self::RgbJpeg)
    }
}

fn decode_error(err: impl std::fmt::Display) -> ImageOpError {
    ImageOpError::Decode {
        detail: err.to_string(),
    }
}

/// A decoder for `bytes`, header read, no pixels decoded.
///
/// `into_decoder` hands the decoder `image`'s default `Limits`, but for JPEG
/// and WebP that only checks the (unlimited) width and height and stores the
/// limit: the `reserve` that enforces the 512 MiB allocation cap lives in
/// `ImageReader::decode`, not here. A decoder from this function must go
/// through [`reserve_pixels`] before its pixels are read.
fn decoder_for(bytes: &[u8]) -> Result<impl ImageDecoder + '_, ImageOpError> {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(decode_error)?
        .into_decoder()
        .map_err(decode_error)
}

/// Reserve the decoded image's size against `image`'s default allocation
/// limit (512 MiB) and hand the decoder what is left, exactly as
/// `ImageReader::decode` does before it allocates.
///
/// Without this, `DynamicImage::from_decoder` allocates whatever the header
/// claims: a JPEG of a few hundred bytes whose SOF says 65535 x 65535 asks for
/// 12.9 GB, which aborts the process rather than failing. The limit is
/// `image`'s rather than the server's 40-million-pixel page ceiling because
/// an import is fitted to Letter after decoding, so a 48-megapixel phone
/// photo is a legitimate input; 512 MiB is about 178 million RGB pixels.
fn reserve_pixels(decoder: &mut impl ImageDecoder) -> Result<(), ImageOpError> {
    let mut limits = image::Limits::default();
    limits.reserve(decoder.total_bytes()).map_err(decode_error)?;
    decoder.set_limits(limits).map_err(decode_error)
}

/// Decode an image and apply its EXIF orientation, so a phone photo arrives
/// upright.
///
/// # Errors
/// [`ImageOpError::Decode`] when the bytes are not a supported image or the
/// header claims more pixels than the decoder's allocation limit admits —
/// refused before anything is allocated.
pub fn decode_oriented(bytes: &[u8]) -> Result<OrientedImage, ImageOpError> {
    let mut decoder = decoder_for(bytes)?;
    reserve_pixels(&mut decoder)?;
    let orientation = decoder.orientation().map_err(decode_error)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(decode_error)?;
    image.apply_orientation(orientation);
    Ok(OrientedImage {
        image,
        exif_transformed: orientation != ExifOrientation::NoTransforms,
    })
}

/// Read an image's stored size and EXIF orientation from its header.
///
/// # Errors
/// [`ImageOpError::Decode`] when the header is not a supported image.
pub fn probe(bytes: &[u8]) -> Result<ImageProbe, ImageOpError> {
    let mut decoder = decoder_for(bytes)?;
    let (width, height) = decoder.dimensions();
    let orientation = decoder.orientation().map_err(decode_error)?;
    Ok(ImageProbe {
        width,
        height,
        exif_transformed: orientation != ExifOrientation::NoTransforms,
    })
}

/// Resample to exactly `width` x `height`; a copy when already that size.
/// Callers compute an aspect-preserving size first
/// first.
#[must_use]
pub fn resize_to(image: &DynamicImage, width: u32, height: u32) -> DynamicImage {
    let (width, height) = (width.max(1), height.max(1));
    if image.width() == width && image.height() == height {
        return image.clone();
    }
    image.resize_exact(width, height, FilterType::Triangle)
}

/// Whether a page carries colour worth keeping.
///
/// Samples every [`STEP`]th pixel; a pixel is coloured when its channel spread
/// exceeds [`COLOUR_SPREAD`], and the page is colour when more than
/// [`COLOUR_PER_MILLE`] in a thousand samples are. A luma image never is.
#[must_use]
pub fn has_colour(image: &DynamicImage) -> bool {
    if matches!(
        image,
        DynamicImage::ImageLuma8(_)
            | DynamicImage::ImageLumaA8(_)
            | DynamicImage::ImageLuma16(_)
            | DynamicImage::ImageLumaA16(_)
    ) {
        return false;
    }
    let rgb = image.to_rgb8();
    let mut sampled = 0_usize;
    let mut coloured = 0_usize;
    for pixel in rgb.pixels().step_by(usize::try_from(STEP).unwrap_or(1)) {
        sampled = sampled.saturating_add(1);
        let [red, green, blue] = pixel.0;
        let spread = red.max(green).max(blue).saturating_sub(red.min(green).min(blue));
        if spread > COLOUR_SPREAD {
            coloured = coloured.saturating_add(1);
        }
    }
    coloured.saturating_mul(1000) > sampled.saturating_mul(COLOUR_PER_MILLE)
}

/// Composite an image with alpha onto white paper and drop the alpha; an
/// image without alpha is returned as it is.
///
/// A transparent PNG's clear pixels are usually stored as black, so read
/// straight through `to_rgb8` they would count as ink and a logo on a clear
/// background would never look blank.
#[must_use]
pub fn flatten_on_white(image: &DynamicImage) -> DynamicImage {
    if !image.color().has_alpha() {
        return image.clone();
    }
    let mut rgba = image.to_rgba8();
    for pixel in rgba.pixels_mut() {
        let [red, green, blue, alpha] = pixel.0;
        let blend = |channel: u8| -> u8 {
            let alpha = u16::from(alpha);
            let mixed = u16::from(channel)
                .saturating_mul(alpha)
                .saturating_add(255_u16.saturating_mul(255_u16.saturating_sub(alpha)))
                .checked_div(255)
                .unwrap_or(255);
            u8::try_from(mixed).unwrap_or(u8::MAX)
        };
        *pixel = image::Rgba([blend(red), blend(green), blend(blue), u8::MAX]);
    }
    DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(rgba).to_rgb8())
}

/// Encode a rendered document page as PNG, or as JPEG when that is smaller
/// for a large page.
///
/// Gray when the page has no colour, RGB when it does. PNG, unless the PNG
/// is over [`JPEG_FALLBACK_ABOVE_BYTES`]; then JPEG at [`JPEG_QUALITY`] is
/// made too and the smaller is kept. Alpha is always dropped. The returned
/// [`PageEncoding`] says which was kept, so the manifest can name it.
///
/// # Errors
/// [`ImageOpError::Encode`] when an encoder fails.
pub fn encode_rendered_page(image: &DynamicImage) -> Result<(Vec<u8>, PageEncoding), ImageOpError> {
    encode_rendered_page_above(image, JPEG_FALLBACK_ABOVE_BYTES)
}

/// [`encode_rendered_page`] with the PNG size that triggers the JPEG try as a
/// parameter, so "keep the smaller" is testable on a small page.
fn encode_rendered_page_above(
    image: &DynamicImage,
    jpeg_above_bytes: usize,
) -> Result<(Vec<u8>, PageEncoding), ImageOpError> {
    let colour = has_colour(image);
    let (flat, png_kind, jpeg_kind) = if colour {
        (
            DynamicImage::ImageRgb8(image.to_rgb8()),
            PageEncoding::RgbPng,
            PageEncoding::RgbJpeg,
        )
    } else {
        (
            DynamicImage::ImageLuma8(image.to_luma8()),
            PageEncoding::GrayPng,
            PageEncoding::GrayJpeg,
        )
    };
    let png = encode_png(&flat)?;
    if png.len() <= jpeg_above_bytes {
        return Ok((png, png_kind));
    }
    // The JPEG is an optimisation: an encoder that refuses the page leaves it
    // as PNG, as `bake_page` does.
    Ok(match encode_jpeg(&flat, JPEG_QUALITY) {
        Ok(jpeg) if jpeg.len() < png.len() => (jpeg, jpeg_kind),
        _ => (png, png_kind),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn ink_to_gray_png_trims_fits_and_greys() {
        // A 1200x600 RGBA page, clear except for an opaque black diagonal.
        let mut page = RgbaImage::new(1200, 600);
        for x in 100..1100_u32 {
            let y = x / 2;
            page.put_pixel(x, y, Rgba([0, 0, 0, 255]));
        }
        let bytes = png_of(&DynamicImage::ImageRgba8(page));
        let (png, width, height) = ink_to_gray_png(&bytes, 600, 200).unwrap().expect("ink found");
        assert!(width <= 600 && height <= 200, "{width}x{height}");
        let back = decode(&png).unwrap();
        assert_eq!((back.width(), back.height()), (width, height));
        assert_eq!(back.color(), image::ColorType::L8);
        // Trimmed: the diagonal (plus margin) is about 1040x545, so it is
        // height-bound at 200 and about 380 wide.
        assert_eq!(height, 200);
        assert!((370..=420).contains(&width), "aspect kept: {width}");
    }

    /// a one-pixel flourish on a row the page lattice never samples is kept.
    #[test]
    fn ink_to_gray_png_keeps_a_thin_flourish_between_lattice_rows() {
        let mut sig = GrayImage::from_pixel(400, 200, Luma([255]));
        for x in 100..110_u32 {
            for y in 100..110_u32 {
                sig.put_pixel(x, y, Luma([0]));
            }
        }
        // Row 101 is not a multiple of `STEP`, and the line runs well past `MARGIN_PX`.
        for x in 110..300_u32 {
            sig.put_pixel(x, 101, Luma([0]));
        }
        let page = DynamicImage::ImageLuma8(sig);
        let lattice = content_bounds(&page, DEFAULT_TOLERANCE).expect("the blob is seen");
        assert!(
            lattice.0 + lattice.2 < 300,
            "control: the lattice misses the line: {lattice:?}"
        );
        let (_, width, _) = ink_to_gray_png(&png_of(&page), 600, 200)
            .unwrap()
            .expect("ink found");
        // 100 - 24 to 299 + 24.
        assert_eq!(width, 248, "the flourish and its margin are kept");
    }

    #[test]
    fn ink_to_gray_png_keeps_a_small_image_and_reports_blank() {
        let mut small = GrayImage::from_pixel(80, 40, Luma([255]));
        for x in 10..70_u32 {
            small.put_pixel(x, 20, Luma([0]));
        }
        let (_, width, height) = ink_to_gray_png(&png_of(&DynamicImage::ImageLuma8(small)), 600, 200)
            .unwrap()
            .expect("ink found");
        assert!(width <= 80 && height <= 40, "never upscaled: {width}x{height}");

        let blank = GrayImage::from_pixel(300, 100, Luma([255]));
        assert_eq!(
            ink_to_gray_png(&png_of(&DynamicImage::ImageLuma8(blank)), 600, 200),
            Ok(None)
        );
        assert!(matches!(
            ink_to_gray_png(b"not an image", 600, 200),
            Err(ImageOpError::Decode { .. })
        ));
    }

    use super::*;

    use image::{
        Rgba,
        RgbaImage,
    };

    fn png_of(image: &DynamicImage) -> Vec<u8> {
        encode_png(image).expect("a test page encodes")
    }

}

#[cfg(test)]
mod import_tests {
    use super::*;
    use image::{
        ColorType,
        Rgb,
    };

    /// Splice an EXIF APP1 segment carrying `orientation` straight after the
    /// JPEG's SOI marker, where a camera writes it. The TIFF body is what
    /// zune-jpeg hands `image` once it strips `Exif\0\0`.
    fn with_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II*\0");
        tiff.extend_from_slice(&8_u32.to_le_bytes());
        tiff.extend_from_slice(&1_u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112_u16.to_le_bytes());
        tiff.extend_from_slice(&3_u16.to_le_bytes());
        tiff.extend_from_slice(&1_u32.to_le_bytes());
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&[0, 0]);
        tiff.extend_from_slice(&0_u32.to_le_bytes());
        let mut segment = b"Exif\0\0".to_vec();
        segment.extend_from_slice(&tiff);
        let length = u16::try_from(segment.len().saturating_add(2)).unwrap();
        let mut spliced = jpeg[..2].to_vec();
        spliced.extend_from_slice(&[0xFF, 0xE1]);
        spliced.extend_from_slice(&length.to_be_bytes());
        spliced.extend_from_slice(&segment);
        spliced.extend_from_slice(&jpeg[2..]);
        spliced
    }

    fn landscape_jpeg() -> Vec<u8> {
        encode_jpeg(&page_with_block(40, 20, Rgb([0, 0, 0])), JPEG_QUALITY).unwrap()
    }

    /// A white RGB page with a filled block in its middle third.
    fn page_with_block(width: u32, height: u32, block: Rgb<u8>) -> DynamicImage {
        // `arithmetic_side_effects` is deny in tests too; checked and
        // saturating forms keep the helper inside it.
        let third = |edge: u32| edge.checked_div(3).unwrap();
        let two_thirds = |edge: u32| edge.saturating_mul(2).checked_div(3).unwrap();
        let mut page = RgbImage::from_pixel(width, height, Rgb([255, 255, 255]));
        for y in third(height)..two_thirds(height) {
            for x in third(width)..two_thirds(width) {
                page.put_pixel(x, y, block);
            }
        }
        DynamicImage::ImageRgb8(page)
    }

    #[test]
    fn a_jpeg_marked_rotate_90_decodes_upright() {
        let rotated = with_exif_orientation(&landscape_jpeg(), 6);
        let oriented = decode_oriented(&rotated).unwrap();
        assert_eq!((oriented.image.width(), oriented.image.height()), (20, 40));
        assert!(oriented.exif_transformed);
    }

    #[test]
    fn a_jpeg_with_no_orientation_or_orientation_1_is_left_alone() {
        for bytes in [landscape_jpeg(), with_exif_orientation(&landscape_jpeg(), 1)] {
            let oriented = decode_oriented(&bytes).unwrap();
            assert_eq!((oriented.image.width(), oriented.image.height()), (40, 20));
            assert!(!oriented.exif_transformed);
        }
    }

    #[test]
    fn probe_reads_stored_size_and_orientation_without_decoding_pixels() {
        let rotated = with_exif_orientation(&landscape_jpeg(), 6);
        assert_eq!(
            probe(&rotated).unwrap(),
            ImageProbe {
                width: 40,
                height: 20,
                exif_transformed: true,
            }
        );
        assert!(probe(b"not an image").is_err());
    }

    #[test]
    fn resize_to_lands_on_the_exact_size_and_leaves_a_match_untouched() {
        let page = page_with_block(400, 300, Rgb([0, 0, 0]));
        let fitted = resize_to(&page, 330, 247);
        assert_eq!((fitted.width(), fitted.height()), (330, 247));
        let same = resize_to(&page, 400, 300);
        assert_eq!(same.as_bytes(), page.as_bytes());
    }

    #[test]
    fn black_on_white_is_gray_and_a_red_block_is_colour() {
        assert!(!has_colour(&page_with_block(100, 100, Rgb([0, 0, 0]))));
        assert!(has_colour(&page_with_block(100, 100, Rgb([200, 0, 0]))));
        assert!(!has_colour(&DynamicImage::ImageLuma8(GrayImage::new(10, 10))));
    }

    #[test]
    fn a_stray_coloured_speck_does_not_make_a_page_colour() {
        let mut page = RgbImage::from_pixel(100, 100, Rgb([255, 255, 255]));
        page.put_pixel(0, 0, Rgb([255, 0, 0]));
        assert!(!has_colour(&DynamicImage::ImageRgb8(page)));
    }

    #[test]
    fn transparency_is_flattened_onto_white_and_opaque_pixels_are_kept() {
        let mut rgba = image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 0, 0]));
        rgba.put_pixel(1, 1, image::Rgba([0, 0, 0, 255]));
        let flat = flatten_on_white(&DynamicImage::ImageRgba8(rgba)).to_rgb8();
        assert_eq!(
            flat.get_pixel(0, 0),
            &Rgb([255, 255, 255]),
            "transparent reads as paper, not ink"
        );
        assert_eq!(flat.get_pixel(1, 1), &Rgb([0, 0, 0]));
        let opaque = page_with_block(9, 9, Rgb([0, 0, 0]));
        assert_eq!(
            flatten_on_white(&opaque).as_bytes(),
            opaque.as_bytes(),
            "no alpha, no change"
        );
    }

    #[test]
    fn a_rendered_page_encodes_as_gray_or_rgb_png_by_its_content() {
        let (gray, encoding) = encode_rendered_page(&page_with_block(30, 30, Rgb([0, 0, 0]))).unwrap();
        assert_eq!(encoding, PageEncoding::GrayPng);
        assert_eq!(image::load_from_memory(&gray).unwrap().color(), ColorType::L8);

        let (colour, encoding) = encode_rendered_page(&page_with_block(30, 30, Rgb([0, 0, 200]))).unwrap();
        assert_eq!(encoding, PageEncoding::RgbPng);
        assert_eq!(image::load_from_memory(&colour).unwrap().color(), ColorType::Rgb8);
    }

    /// A real 16 x 16 JPEG whose SOF0 header has been rewritten to claim
    /// `width` x `height`: a few hundred bytes on disk that would decode to
    /// `width * height * 3` bytes of RGB.
    fn jpeg_claiming(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = encode_jpeg(&page_with_block(16, 16, Rgb([0, 0, 0])), JPEG_QUALITY).unwrap();
        // SOF0: FF C0, length (2), precision (1), height (2), width (2).
        let sof = bytes
            .windows(2)
            .position(|marker| marker == [0xFF, 0xC0])
            .expect("a baseline JPEG carries SOF0");
        let at = |offset: usize| sof.checked_add(offset).unwrap();
        bytes[at(5)..at(7)].copy_from_slice(&height.to_be_bytes());
        bytes[at(7)..at(9)].copy_from_slice(&width.to_be_bytes());
        bytes
    }

    /// Refused by the allocation limit, before any pixel buffer exists. A
    /// decode that allocated first and then failed on the missing pixel data
    /// is also an `Err`, so the reason is what tells the two apart.
    fn refused_by_the_limit<T>(result: Result<T, ImageOpError>) -> bool {
        matches!(result, Err(ImageOpError::Decode { detail }) if detail.contains("limit"))
    }

    #[test]
    fn a_jpeg_header_claiming_576_mb_is_a_decode_error_not_an_allocation() {
        let bomb = jpeg_claiming(16_000, 12_000);
        assert_eq!(
            probe(&bomb).map(|probe| (probe.width, probe.height)),
            Ok((16_000, 12_000))
        );
        assert!(
            refused_by_the_limit(decode_oriented(&bomb)),
            "the import decode must reserve before it allocates"
        );
        assert!(
            refused_by_the_limit(decode(&bomb)),
            "the capture decode already reserves (`ImageReader::decode`); pinned"
        );
    }

    #[test]
    fn a_jpeg_header_claiming_the_largest_jpeg_is_refused_quickly() {
        // 65535 x 65535 x 3 is about 12.9 GB: allocating it would abort the
        // process rather than fail. This test finishing at all is the proof.
        let bomb = jpeg_claiming(u16::MAX, u16::MAX);
        assert!(refused_by_the_limit(decode_oriented(&bomb)));
        assert!(refused_by_the_limit(decode(&bomb)));
    }

    #[cfg(feature = "webp")]
    #[test]
    fn a_webp_header_claiming_most_of_a_gigabyte_is_a_decode_error() {
        // A lossless 16 x 16 WebP, its VP8L header rewritten to claim
        // 16383 x 16383 (14 bits each, stored minus one). Not the format's
        // 16384: `image-webp` 0.2.4 reads `(1 + header) & 0x3FFF`, so that
        // one wraps to 0.
        let mut bytes = Vec::new();
        DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(16, 16, image::Rgba([0, 0, 0, 255])))
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::WebP)
            .unwrap();
        let vp8l = bytes
            .windows(4)
            .position(|tag| tag == b"VP8L")
            .expect("a lossless WebP carries a VP8L chunk");
        // Tag (4), chunk size (4), signature 0x2F (1), then 32 header bits.
        let header = vp8l.checked_add(9).unwrap();
        let mut bits = u32::from_le_bytes(bytes[header..header.checked_add(4).unwrap()].try_into().unwrap());
        bits = (bits & !0x0FFF_FFFF) | 0x3FFE | (0x3FFE << 14);
        bytes[header..header.checked_add(4).unwrap()].copy_from_slice(&bits.to_le_bytes());
        assert_eq!(
            probe(&bytes).map(|probe| (probe.width, probe.height)),
            Ok((16_383, 16_383))
        );
        assert!(refused_by_the_limit(decode_oriented(&bytes)));
    }

    /// A Letter page at 300 dpi (2550 x 3300): a soft vertical gradient with
    /// mild pseudo-random grain, the way a scanner-made PDF's page image
    /// renders. `colour` tints it. Deterministic, no `rand`.
    fn photographic_page(colour: bool) -> DynamicImage {
        let mut seed = 0x2545_F491_u32;
        let mut grain = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            u8::try_from(seed % 17).unwrap()
        };
        let (width, height) = (2550_u32, 3300_u32);
        let base =
            |y: u32| u8::try_from(y.saturating_mul(160).checked_div(height).unwrap().saturating_add(60)).unwrap();
        if colour {
            DynamicImage::ImageRgb8(RgbImage::from_fn(width, height, |_, y| {
                let level = base(y).saturating_add(grain());
                Rgb([level, level.saturating_sub(40), level.saturating_sub(80)])
            }))
        } else {
            DynamicImage::ImageLuma8(GrayImage::from_fn(width, height, |_, y| {
                image::Luma([base(y).saturating_add(grain())])
            }))
        }
    }

    /// A Letter page at 300 dpi set like typed text: black word-shaped bars
    /// of varying width on white, line after line.
    fn text_page() -> DynamicImage {
        let (width, height) = (2550_u32, 3300_u32);
        DynamicImage::ImageLuma8(GrayImage::from_fn(width, height, |x, y| {
            let line = y % 50;
            let word = (x.saturating_mul(7) ^ y.checked_div(50).unwrap().saturating_mul(13)) % 90;
            let inked = (150..width.saturating_sub(150)).contains(&x)
                && (150..height.saturating_sub(150)).contains(&y)
                && (10..34).contains(&line)
                && word < 70;
            image::Luma([if inked { 0 } else { 255 }])
        }))
    }

    #[test]
    fn a_text_page_stays_png_under_the_fallback_size() {
        let (bytes, encoding) = encode_rendered_page(&text_page()).unwrap();
        assert_eq!(encoding, PageEncoding::GrayPng, "{} bytes", bytes.len());
        assert!(bytes.len() <= JPEG_FALLBACK_ABOVE_BYTES, "{} bytes", bytes.len());
        assert_eq!(image::load_from_memory(&bytes).unwrap().color(), ColorType::L8);
    }

    #[test]
    fn a_photographic_gray_page_over_the_fallback_size_files_as_gray_jpeg() {
        let page = photographic_page(false);
        let png = encode_png(&page).unwrap();
        assert!(
            png.len() > JPEG_FALLBACK_ABOVE_BYTES,
            "the fixture must be over: {}",
            png.len()
        );
        let (bytes, encoding) = encode_rendered_page(&page).unwrap();
        assert_eq!(encoding, PageEncoding::GrayJpeg);
        assert!(encoding.is_jpeg());
        assert!(bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
        assert!(bytes.len() < png.len(), "{} vs PNG {}", bytes.len(), png.len());
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!(decoded.color(), ColorType::L8, "a gray page stays gray as JPEG");
        assert_eq!((decoded.width(), decoded.height()), (2550, 3300));
    }

    #[test]
    fn a_photographic_colour_page_over_the_fallback_size_files_as_rgb_jpeg() {
        let (bytes, encoding) = encode_rendered_page(&photographic_page(true)).unwrap();
        assert_eq!(encoding, PageEncoding::RgbJpeg);
        assert_eq!(image::load_from_memory(&bytes).unwrap().color(), ColorType::Rgb8);
    }

    #[test]
    fn over_the_fallback_size_the_smaller_encoding_is_kept() {
        // A blank page is a tiny PNG and a larger JPEG; with the threshold at
        // zero both are made, and the PNG wins.
        let blank = DynamicImage::ImageLuma8(GrayImage::from_pixel(600, 800, image::Luma([255])));
        let (bytes, encoding) = encode_rendered_page_above(&blank, 0).unwrap();
        assert_eq!(encoding, PageEncoding::GrayPng);
        assert_eq!(bytes, encode_png(&blank).unwrap());
    }

    #[test]
    fn a_colour_scan_keeps_colour_as_jpeg_even_when_its_content_is_gray() {
        // `encode_rendered_page` samples content and would file this as gray;
        // a scan keeps its capture's channels, so the profile stays true.
        let page = DynamicImage::ImageRgb8(photographic_page(false).to_rgb8());
        assert!(!has_colour(&page), "the sheet itself is black and white");
        let (bytes, encoding) = bake_page(&encode_png(&page).unwrap(), None, Orientation::Upright).unwrap();
        assert_eq!(encoding, BakedEncoding::Jpeg);
        assert_eq!(image::load_from_memory(&bytes).unwrap().color(), ColorType::Rgb8);
        let (_, tinted) = bake_page(
            &encode_png(&photographic_page(true)).unwrap(),
            None,
            Orientation::Upright,
        )
        .unwrap();
        assert_eq!(tinted, BakedEncoding::Jpeg);
    }

}
