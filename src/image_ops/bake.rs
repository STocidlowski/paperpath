//! Bake a page: apply what was decided about it and encode it for keeping.
//!
//! An application usually holds a captured page's bytes untouched while a
//! person reviews it, with a whitening level, a straighten angle and a quarter
//! turn carried beside it as decisions. Baking applies them, once, and picks
//! the smaller of PNG and JPEG for a page too big to keep as PNG.
//! [`inspect_rgba`] renders the same result small, for showing it first.

use image::{
    DynamicImage,
    codecs::jpeg::JpegEncoder,
};

use super::{
    Background,
    ImageOpError,
    Orientation,
    apply_deskew,
    apply_deskew_filled,
    apply_whiten,
    decode,
    downscale_to,
    encode_png,
    rotate,
};

/// The eight bytes every PNG starts with.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

fn encode_error(err: impl std::fmt::Display) -> ImageOpError {
    ImageOpError::Encode {
        detail: err.to_string(),
    }
}

/// Apply a page's orientation to its captured bytes, ready for the bundle.
///
/// This is the one place pixels are rotated (sprint decision 2). An `Upright`
/// page comes back byte-for-byte **without being decoded**: most pages are
/// never turned, and decoding and re-encoding a 12 MB capture to produce the
/// same pixels would cost seconds per page in a debug build while quietly
/// changing the encoding of bytes the operator never touched. Any other
/// orientation decodes, turns the pixels once and re-encodes as PNG.
///
/// # Errors
/// [`ImageOpError::Decode`] when a turned page's bytes are not a supported
/// image; [`ImageOpError::Encode`] when the turned page cannot be written
/// back. An `Upright` page cannot fail.
pub fn bake(bytes: &[u8], orientation: Orientation) -> Result<Vec<u8>, ImageOpError> {
    bake_with_deskew(bytes, None, orientation)
}

/// Bake an explicitly accepted deskew suggestion and quarter-turn metadata.
///
/// `deskew_degrees` is never inferred here: the editor supplies it only after
/// an operator presses **Straighten**. Keeping estimation and mutation in
/// separate calls is the safety boundary which prevents a confidence score
/// from silently altering a page.
pub fn bake_with_deskew(
    bytes: &[u8],
    deskew_degrees: Option<f32>,
    orientation: Orientation,
) -> Result<Vec<u8>, ImageOpError> {
    if orientation == Orientation::Upright && deskew_degrees.is_none() {
        return Ok(bytes.to_vec());
    }
    let image = decode(bytes)?;
    let image = deskew_degrees.map_or(image.clone(), |angle| apply_deskew(&image, angle));
    encode_png(&rotate(&image, orientation))
}

/// How [`bake_page`] encoded a captured page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BakedEncoding {
    /// The captured bytes, untouched: the manifest names the capture's type.
    AsCaptured,
    /// Re-encoded as PNG (the page was turned or straightened).
    Png,
    /// Re-encoded as JPEG at [`JPEG_QUALITY`]: the PNG was over
    /// [`JPEG_FALLBACK_ABOVE_BYTES`] and the JPEG came out smaller.
    Jpeg,
}

/// Bake a **scanned** page for the bundle: [`bake_with_deskew`], then the
/// import path's size rule applied to the result.
///
/// A gray 300 dpi page from a document scanner is about 6 MB of noisy PNG, so
/// fourteen of them fill the 94 MB bundle. When the PNG (the capture itself
/// for an untouched page, the re-encode for a turned or straightened one) is
/// over [`JPEG_FALLBACK_ABOVE_BYTES`], a JPEG at [`JPEG_QUALITY`] is made from
/// the same pixels and the smaller is kept.
///
/// The channel layout is the **capture's**, never sampled from the content: a
/// gray capture stays single-channel and a colour capture stays RGB even when
/// the sheet happens to be black and white, so the bytes keep matching whatever
/// the application recorded about how the page was captured. The
/// pixel dimensions never change. A small page, and any JPEG or WebP capture
/// left upright, is returned untouched without being decoded. A turned JPEG
/// capture files as PNG, never as a second JPEG generation, and a JPEG encode
/// that fails leaves the page as PNG rather than failing it.
///
/// # Errors
/// [`ImageOpError::Decode`] when bytes that must be decoded are not a
/// supported image; [`ImageOpError::Encode`] when an encoder fails.
pub fn bake_page(
    bytes: &[u8],
    deskew_degrees: Option<f32>,
    orientation: Orientation,
) -> Result<(Vec<u8>, BakedEncoding), ImageOpError> {
    bake_page_whitened(bytes, None, deskew_degrees, orientation, Background::Light)
}

/// [`bake_page`], with the page's paper first lifted to white.
///
/// `whiten` is the page's threshold ([`apply_whiten`]); `None` is
/// [`bake_page`] exactly, byte for byte. Whitening comes first, before the straighten and
/// the turn, as [`inspect_rgba`] and the capture's thumbnail apply it, so
/// what the operator saw is what is filed.
///
/// `backing` is the one the page was scanned against: a straighten fills its
/// new corners with it. [`bake_page`] is [`Background::Light`].
///
/// # Errors
/// As [`bake_page`].
pub fn bake_page_whitened(
    bytes: &[u8],
    whiten: Option<u8>,
    deskew_degrees: Option<f32>,
    orientation: Orientation,
    backing: Background,
) -> Result<(Vec<u8>, BakedEncoding), ImageOpError> {
    bake_page_with(
        bytes,
        whiten,
        deskew_degrees,
        orientation,
        backing,
        JPEG_FALLBACK_ABOVE_BYTES,
        &|pixels| encode_jpeg(pixels, JPEG_QUALITY),
    )
}

/// [`bake_page`] with the PNG size that triggers the JPEG try as a parameter,
/// so the JPEG path is testable on a small page.
/// The two numbers a bake's JPEG fallback turns on, for an application whose
/// limits are not this crate's defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BakeOptions {
    /// A page whose PNG is larger than this is also encoded as JPEG, and the
    /// smaller of the two is kept. Default [`JPEG_FALLBACK_ABOVE_BYTES`].
    pub jpeg_above_bytes: usize,
    /// The quality of that JPEG, 1 to 100. Default [`JPEG_QUALITY`].
    pub jpeg_quality: u8,
}

impl Default for BakeOptions {
    fn default() -> Self {
        Self {
            jpeg_above_bytes: JPEG_FALLBACK_ABOVE_BYTES,
            jpeg_quality: JPEG_QUALITY,
        }
    }
}

/// [`bake_page_whitened`] with the JPEG fallback's threshold and quality
/// chosen by the caller.
///
/// # Errors
/// As [`bake_page_whitened`].
pub fn bake_page_with_options(
    bytes: &[u8],
    whiten: Option<u8>,
    deskew_degrees: Option<f32>,
    orientation: Orientation,
    backing: Background,
    options: &BakeOptions,
) -> Result<(Vec<u8>, BakedEncoding), ImageOpError> {
    bake_page_with(
        bytes,
        whiten,
        deskew_degrees,
        orientation,
        backing,
        options.jpeg_above_bytes,
        &|pixels| encode_jpeg(pixels, options.jpeg_quality),
    )
}

#[cfg(test)]
fn bake_page_above(
    bytes: &[u8],
    deskew_degrees: Option<f32>,
    orientation: Orientation,
    jpeg_above_bytes: usize,
) -> Result<(Vec<u8>, BakedEncoding), ImageOpError> {
    bake_page_with(
        bytes,
        None,
        deskew_degrees,
        orientation,
        Background::Light,
        jpeg_above_bytes,
        &|pixels| encode_jpeg(pixels, JPEG_QUALITY),
    )
}

/// [`bake_page_whitened`] with the size threshold and the JPEG encoder as
/// parameters, so both are testable. `&dyn`, not generic, so nothing here is
/// instantiated outside this crate (quirk 8).
fn bake_page_with(
    bytes: &[u8],
    whiten: Option<u8>,
    deskew_degrees: Option<f32>,
    orientation: Orientation,
    backing: Background,
    jpeg_above_bytes: usize,
    jpeg_encoder: &dyn Fn(&DynamicImage) -> Result<Vec<u8>, ImageOpError>,
) -> Result<(Vec<u8>, BakedEncoding), ImageOpError> {
    let untouched = orientation == Orientation::Upright && deskew_degrees.is_none() && whiten.is_none();
    if untouched && (bytes.len() <= jpeg_above_bytes || !bytes.starts_with(PNG_SIGNATURE)) {
        return Ok((bytes.to_vec(), BakedEncoding::AsCaptured));
    }
    let decoded = decode(bytes)?;
    let (png, png_kind, pixels) = if untouched {
        (bytes.to_vec(), BakedEncoding::AsCaptured, decoded)
    } else {
        let lifted = match whiten {
            Some(threshold) => apply_whiten(&decoded, threshold),
            None => decoded,
        };
        let straight = match deskew_degrees {
            Some(angle) => apply_deskew_filled(&lifted, angle, backing),
            None => lifted,
        };
        let turned = rotate(&straight, orientation);
        (encode_png(&turned)?, BakedEncoding::Png, turned)
    };
    // A JPEG capture that was turned is already one lossy generation in;
    // its PNG is what it filed as before, and a second JPEG would lose more
    //. Only a PNG capture is offered the JPEG.
    if png.len() <= jpeg_above_bytes || bytes.starts_with(JPEG_SIGNATURE) {
        return Ok((png, png_kind));
    }
    // The JPEG is an optimisation: an encoder that refuses the page (a side
    // over 65,535 px) leaves it as PNG rather than failing it.
    match jpeg_encoder(&pixels) {
        Ok(jpeg) if jpeg.len() < png.len() => Ok((jpeg, BakedEncoding::Jpeg)),
        Ok(_) => Ok((png, png_kind)),
        Err(error) => {
            log::warn!("paperpath: a page kept its PNG because the JPEG encode failed: {error}");
            Ok((png, png_kind))
        }
    }
}

/// The three bytes every JPEG starts with (SOI and the first marker's 0xFF).

const JPEG_SIGNATURE: &[u8] = &[0xFF, 0xD8, 0xFF];

/// JPEG quality for a re-encoded photo, photographic page, or large scanned
/// page.
///
/// 95 by decision, 2026-10-03, when scanned pages joined imports
/// in going lossy above [`JPEG_FALLBACK_ABOVE_BYTES`] ("we just need it to
/// be a readable, renderable PDF"): print on a form stays crisp, and a 12 MP
/// phone picture fitted to Letter stays far under a 25 MB per-page cap. It was 90; the change was measured on a corpus of scanned pages.
pub const JPEG_QUALITY: u8 = 95;

/// The PNG size above which a bake also tries JPEG and
/// keeps the smaller.
///
/// A text or form page at 300 dpi is a few hundred KB as PNG and stays PNG,
/// lossless. A scanner-made PDF wraps a photographic image per page, and that
/// renders to a 10-17 MB RGB PNG against under 2 MB as JPEG at
/// [`JPEG_QUALITY`] (measured on Letter at 300 dpi), enough to push a
/// ten-page packet over the bundle limit.
pub const JPEG_FALLBACK_ABOVE_BYTES: usize = 1_500_000;

/// Encode an image as baseline JPEG at `quality` (clamped to 1-100): gray
/// for a luma image, RGB otherwise. Alpha is dropped.
///
/// No chroma subsampling: `image` 0.25's `JpegEncoder::new_with_quality`
/// writes every component at 1x1 sampling, so colour is 4:4:4, whatever that
/// crate's own doc comment says about 4:2:2 (verified by the 2026-10-03
/// review). A gray page is one component.
///
/// # Errors
/// [`ImageOpError::Encode`] when the JPEG encoder fails.
pub fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, ImageOpError> {
    let flat = if image.color().has_color() {
        DynamicImage::ImageRgb8(image.to_rgb8())
    } else {
        DynamicImage::ImageLuma8(image.to_luma8())
    };
    let mut bytes = Vec::new();
    flat.write_with_encoder(JpegEncoder::new_with_quality(&mut bytes, quality.clamp(1, 100)))
        .map_err(encode_error)?;
    Ok(bytes)
}
/// A page as it will be filed, as RGBA pixels small enough to be one egui
/// texture: the page inspector's full-page view.
///
/// Decodes `bytes`, then [`inspect_rgba_from_image`]. Non-generic, like
/// every entry point here, so the codec loops stay at this crate's opt-level
///.
///
/// A page's whitening, when it has one, is applied first and at full size,
/// exactly as [`bake_page_whitened`] applies it, so the inspector shows the
/// paper the bake will file. `backing` fills a straighten's corners, again as
/// the bake does.
///
/// # Errors
/// [`ImageOpError::Decode`] when the bytes are not a supported image.
pub fn inspect_rgba(
    bytes: &[u8],
    whiten: Option<u8>,
    deskew_degrees: Option<f32>,
    orientation: Orientation,
    max_edge: u32,
    backing: Background,
) -> Result<(Vec<u8>, usize, usize), ImageOpError> {
    let decoded = decode(bytes)?;
    let image = match whiten {
        Some(threshold) => apply_whiten(&decoded, threshold),
        None => decoded,
    };
    Ok(inspect_rgba_from_image(
        &image,
        deskew_degrees,
        orientation,
        max_edge,
        backing,
    ))
}

/// Apply an accepted straighten and a quarter-turn the way the bake does, and
/// hold the result inside `max_edge` on both axes.
///
/// Downscales **first**, so the straighten and the turn touch at most
/// `max_edge²` pixels rather than a full 300 dpi capture, and again
/// **last**, because a straighten expands the canvas (see
/// [`apply_deskew`]). At view size the order makes no visible difference.
#[must_use]
pub fn inspect_rgba_from_image(
    image: &DynamicImage,
    deskew_degrees: Option<f32>,
    orientation: Orientation,
    max_edge: u32,
    backing: Background,
) -> (Vec<u8>, usize, usize) {
    let edge = max_edge.max(1);
    let fitted = downscale_to(image, edge);
    let straightened = match deskew_degrees {
        Some(angle) => apply_deskew_filled(&fitted, angle, backing),
        None => fitted,
    };
    let turned = rotate(&straightened, orientation);
    let rgba = downscale_to(&turned, edge).to_rgba8();
    let width = usize::try_from(rgba.width()).unwrap_or(0);
    let height = usize::try_from(rgba.height()).unwrap_or(0);
    (rgba.into_raw(), width, height)
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::image_ops::*;

    #[test]
    fn the_options_default_to_the_documented_numbers_and_are_honoured() {
        assert_eq!(
            BakeOptions::default(),
            BakeOptions {
                jpeg_above_bytes: JPEG_FALLBACK_ABOVE_BYTES,
                jpeg_quality: JPEG_QUALITY
            }
        );
        // A noisy gray page, turned: PNG by default at this size, JPEG once
        // the caller says any size is too big for PNG.
        let mut seed = 7_u32;
        let noisy = GrayImage::from_fn(300, 300, |_, _| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            Luma([u8::try_from((seed >> 16) % 256).unwrap()])
        });
        let png = encode_png(&DynamicImage::ImageLuma8(noisy)).unwrap();
        let turned = |options: &BakeOptions| {
            bake_page_with_options(&png, None, None, Orientation::Clockwise90, Background::Light, options).unwrap().1
        };
        assert_eq!(turned(&BakeOptions::default()), BakedEncoding::Png);
        let eager = BakeOptions {
            jpeg_above_bytes: 0,
            jpeg_quality: 50,
        };
        assert_eq!(turned(&eager), BakedEncoding::Jpeg);
    }

    #[test]
    fn downscale_rgba_shrinks_large_and_keeps_small() {
        let small = DynamicImage::ImageRgba8(image::RgbaImage::new(3, 2));
        let (px, w, h) = downscale_rgba(&small, 4096);
        assert_eq!((w, h, px.len()), (3, 2, 24));
        let big = DynamicImage::ImageRgba8(image::RgbaImage::new(40, 20));
        let (_, w, h) = downscale_rgba(&big, 10);
        assert_eq!((w, h), (10, 5));
    }

    use super::*;

    use image::{
        GenericImageView as _,
        GrayImage,
        Luma,
        Rgb,
        RgbImage,
        Rgba,
        RgbaImage,
    };

    fn png_of(image: &DynamicImage) -> Vec<u8> {
        encode_png(image).expect("a test page encodes")
    }

    #[test]
    fn inspect_rgba_fits_the_edge_after_a_quarter_turn() {
        let page = DynamicImage::ImageLuma8(GrayImage::from_pixel(400, 200, Luma([255])));

        let (pixels, width, height) = inspect_rgba(
            &png_of(&page),
            None,
            None,
            Orientation::Clockwise90,
            100,
            Background::Light,
        )
        .expect("decodes");

        assert_eq!((width, height), (50, 100), "turned, then held to the edge");
        assert_eq!(pixels.len(), width * height * 4, "RGBA, four bytes a pixel");
    }

    #[test]
    fn inspect_rgba_turns_the_page_exactly_as_bake_does() {
        let page = six_pixel_page();

        let (pixels, width, height) = inspect_rgba(
            &png_of(&page),
            None,
            None,
            Orientation::Clockwise90,
            1000,
            Background::Light,
        )
        .expect("decodes");

        let expected = rotate(&page, Orientation::Clockwise90).to_rgba8();
        assert_eq!(
            (width, height),
            (
                usize::try_from(expected.width()).unwrap(),
                usize::try_from(expected.height()).unwrap()
            )
        );
        assert_eq!(pixels, expected.into_raw(), "the pixels the bundle will carry");
    }

    #[test]
    fn inspect_rgba_straightens_exactly_as_bake_does() {
        // the full-page view shows the page as it will be filed,
        // straighten included, when no downscale fires. A page with
        // structure in both axes, so a wrong angle sign or turn shows.
        let page = DynamicImage::ImageRgb8(RgbImage::from_fn(48, 64, |x, y| {
            let shade = |value: u32| u8::try_from(value & 0xFF).unwrap();
            Rgb([
                shade(x.wrapping_mul(5)),
                shade(y.wrapping_mul(3)),
                shade(x.wrapping_add(y).wrapping_mul(7)),
            ])
        }));
        let bytes = png_of(&page);
        for angle in [3.0_f32, -2.6] {
            for orientation in [
                Orientation::Upright,
                Orientation::Clockwise90,
                Orientation::UpsideDown,
                Orientation::Anticlockwise90,
            ] {
                let (pixels, width, height) =
                    inspect_rgba(&bytes, None, Some(angle), orientation, 1000, Background::Light).expect("decodes");
                let filed = decode(&bake_with_deskew(&bytes, Some(angle), orientation).expect("bakes"))
                    .expect("the baked page decodes")
                    .to_rgba8();
                assert_eq!(
                    (width, height),
                    (
                        usize::try_from(filed.width()).unwrap(),
                        usize::try_from(filed.height()).unwrap()
                    ),
                    "{angle} {orientation:?}"
                );
                assert_eq!(
                    pixels,
                    filed.into_raw(),
                    "{angle} {orientation:?}: the pixels that are filed"
                );
            }
        }
    }

    #[test]
    fn inspect_rgba_with_a_straighten_stays_inside_the_edge() {
        let page = DynamicImage::ImageLuma8(GrayImage::from_pixel(300, 400, Luma([255])));

        let (_, width, height) = inspect_rgba(
            &png_of(&page),
            None,
            Some(3.0),
            Orientation::Upright,
            200,
            Background::Light,
        )
        .expect("decodes");

        assert!(
            width <= 200 && height <= 200,
            "the expanded canvas is capped too: {width}x{height}"
        );
    }

    #[test]
    fn inspect_rgba_of_rubbish_is_a_decode_error_not_a_panic() {
        assert!(matches!(
            inspect_rgba(
                b"not an image",
                None,
                None,
                Orientation::Upright,
                100,
                Background::Light
            ),
            Err(ImageOpError::Decode { .. })
        ));
    }

    /// A distinct color for each of the six cells of the 2 x 3 test page.
    fn cell_color(x: u32, y: u32) -> Rgba<u8> {
        match (x, y) {
            (0, 0) => Rgba([10, 10, 200, 255]),
            (1, 0) => Rgba([110, 10, 200, 255]),
            (0, 1) => Rgba([10, 90, 200, 255]),
            (1, 1) => Rgba([110, 90, 200, 255]),
            (0, 2) => Rgba([10, 170, 200, 255]),
            (1, 2) => Rgba([110, 170, 200, 255]),
            _ => panic!("({x},{y}) is outside the 2 x 3 page"),
        }
    }

    /// 2 wide by 3 tall, every pixel a different color, so each one can be
    /// tracked to where a turn puts it.
    fn six_pixel_page() -> DynamicImage {
        DynamicImage::ImageRgba8(RgbaImage::from_fn(2, 3, cell_color))
    }

    #[test]
    fn baking_an_upright_page_returns_the_bytes_untouched() {
        let png = encode_png(&page_with_block(40, 20, 5, 5, 10, 10)).unwrap();
        assert_eq!(bake(&png, Orientation::Upright).unwrap(), png);
    }

    #[test]
    fn baking_an_upright_page_does_not_decode_it() {
        // Pinned so a future "validate everything" change is deliberate: an
        // untouched page costs nothing and is passed through as captured.
        let junk = b"not an image at all";
        assert_eq!(bake(junk, Orientation::Upright).unwrap(), junk.to_vec());
    }

    #[test]
    fn baking_a_turned_page_rotates_the_pixels_into_the_bytes() {
        let page = page_with_block(40, 20, 0, 0, 10, 20);
        let png = encode_png(&page).unwrap();
        let baked = bake(&png, Orientation::Clockwise90).unwrap();
        assert_ne!(baked, png, "a turned page must be re-encoded");
        let decoded = decode(&baked).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (20, 40));
        // The dark strip down the source's left edge is now along the top.
        assert_eq!(decoded.get_pixel(19, 0), Rgba([10, 10, 10, 255]));
        assert_eq!(decoded.get_pixel(0, 39), Rgba([255, 255, 255, 255]));
    }

    #[test]
    fn baking_a_turned_page_from_rubbish_is_a_decode_error() {
        assert!(matches!(
            bake(b"not an image at all", Orientation::UpsideDown),
            Err(ImageOpError::Decode { .. })
        ));
    }

    /// A white page with one dark rectangle at `(x, y)`.
    fn page_with_block(width: u32, height: u32, x: u32, y: u32, w: u32, h: u32) -> DynamicImage {
        let mut buffer = RgbImage::from_pixel(width, height, Rgb([255, 255, 255]));
        for py in y..y.saturating_add(h) {
            for px in x..x.saturating_add(w) {
                if px < width && py < height {
                    buffer.put_pixel(px, py, Rgb([10, 10, 10]));
                }
            }
        }
        DynamicImage::ImageRgb8(buffer)
    }

    #[test]
    fn upscaling_doubles_both_dimensions() {
        let page = page_with_block(64, 32, 8, 8, 16, 8);
        let big = upscale_2x(&page);
        assert_eq!((big.width(), big.height()), (128, 64));
    }

    #[test]
    fn thumbnails_fit_inside_the_requested_edge() {
        let page = page_with_block(1000, 2000, 0, 0, 500, 500);
        let (pixels, width, height) = thumbnail_rgba(&page, 100);
        assert!(width <= 100 && height <= 100, "{width}x{height}");
        assert_eq!(pixels.len(), width.saturating_mul(height).saturating_mul(4));
    }

    /// The JPEG fallback: when a page is offered a JPEG, and when it is not.
    mod jpeg_fallback {
        #[allow(unused_imports)]
        use image::{
            ColorType,
            DynamicImage,
            GrayImage,
            Luma,
            Rgb,
            RgbImage,
        };

        #[allow(unused_imports)]
        use super::super::*;
        #[allow(unused_imports)]
        use crate::image_ops::*;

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
        fn a_jpeg_of_a_gray_image_is_gray() {
            let gray = DynamicImage::ImageLuma8(GrayImage::from_pixel(8, 8, image::Luma([90])));
            let bytes = encode_jpeg(&gray, JPEG_QUALITY).unwrap();
            assert_eq!(image::load_from_memory(&bytes).unwrap().color(), ColorType::L8);
        }

        #[test]
        fn a_jpeg_round_trips_at_its_size() {
            let bytes = encode_jpeg(&page_with_block(64, 48, Rgb([10, 120, 30])), JPEG_QUALITY).unwrap();
            assert!(bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
            let decoded = image::load_from_memory(&bytes).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (64, 48));
        }

        // --- bake_page: a scanned page under the import path's size rule ---------

        #[test]
        fn a_noisy_gray_scan_over_the_fallback_size_bakes_to_a_smaller_gray_jpeg() {
            let page = photographic_page(false);
            let png = encode_png(&page).unwrap();
            assert!(
                png.len() > JPEG_FALLBACK_ABOVE_BYTES,
                "the fixture must be over: {}",
                png.len()
            );
            let (bytes, encoding) = bake_page(&png, None, Orientation::Upright).unwrap();
            assert_eq!(encoding, BakedEncoding::Jpeg);
            assert!(bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
            assert!(bytes.len() < png.len(), "{} vs PNG {}", bytes.len(), png.len());
            let decoded = image::load_from_memory(&bytes).unwrap();
            assert_eq!(decoded.color(), ColorType::L8, "gray stays single-channel");
            assert_eq!((decoded.width(), decoded.height()), (2550, 3300));
        }

        #[test]
        fn a_text_scan_under_the_fallback_size_is_filed_untouched() {
            let png = encode_png(&text_page()).unwrap();
            assert!(png.len() <= JPEG_FALLBACK_ABOVE_BYTES, "{} bytes", png.len());
            assert_eq!(
                bake_page(&png, None, Orientation::Upright).unwrap(),
                (png.clone(), BakedEncoding::AsCaptured),
                "byte for byte, never decoded"
            );
            let (turned, encoding) = bake_page(&png, None, Orientation::Clockwise90).unwrap();
            assert_eq!(encoding, BakedEncoding::Png, "a turned text page stays lossless");
            assert_eq!(turned, bake(&png, Orientation::Clockwise90).unwrap());
        }

        #[test]
        fn a_jpeg_capture_left_upright_is_never_re_encoded() {
            let jpeg = encode_jpeg(&photographic_page(false), JPEG_QUALITY).unwrap();
            assert_eq!(
                bake_page_above(&jpeg, None, Orientation::Upright, 0).unwrap(),
                (jpeg.clone(), BakedEncoding::AsCaptured)
            );
        }

        #[test]
        fn the_jpeg_carries_the_turn_and_the_straighten() {
            // Threshold zero forces the JPEG try on a small page; scanner-like
            // grain makes it smaller than the PNG. The JPEG must be the very
            // pixels `bake_with_deskew` turns and straightens, at its size.
            let mut seed = 0x2545_F491_u32;
            let page = DynamicImage::ImageLuma8(GrayImage::from_fn(300, 400, |_, y| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let grain = u8::try_from(seed % 17).unwrap();
                Luma([u8::try_from(y % 160).unwrap().saturating_add(60).saturating_add(grain)])
            }));
            let png = encode_png(&page).unwrap();
            for orientation in [Orientation::Clockwise90, Orientation::UpsideDown] {
                let expected = decode(&bake_with_deskew(&png, Some(4.0), orientation).unwrap()).unwrap();
                let (bytes, encoding) = bake_page_above(&png, Some(4.0), orientation, 0).unwrap();
                assert_eq!(encoding, BakedEncoding::Jpeg, "{orientation:?}");
                let decoded = image::load_from_memory(&bytes).unwrap();
                assert_eq!(decoded.color(), ColorType::L8, "{orientation:?}");
                assert_eq!(
                    (decoded.width(), decoded.height()),
                    (expected.width(), expected.height()),
                    "{orientation:?}"
                );
                assert_ne!(
                    (decoded.width(), decoded.height()),
                    (300, 400),
                    "{orientation:?}: straightened"
                );
            }
        }

        /// The 300 x 400 grain page of `the_jpeg_carries_the_turn_and_the_straighten`:
        /// small, and noisy enough that JPEG beats PNG on it.
        fn small_grain_page() -> DynamicImage {
            let mut seed = 0x2545_F491_u32;
            DynamicImage::ImageLuma8(GrayImage::from_fn(300, 400, |_, y| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let grain = u8::try_from(seed % 17).unwrap();
                Luma([u8::try_from(y % 160).unwrap().saturating_add(60).saturating_add(grain)])
            }))
        }

        #[test]
        fn a_small_turned_page_stays_lossless_although_jpeg_would_be_smaller() {
            // without the 1.5 MB threshold every turned page would
            // try JPEG and keep the smaller, and this small noisy one would file
            // lossy. Threshold zero proves JPEG would win; the default keeps PNG.
            let png = encode_png(&small_grain_page()).unwrap();
            assert!(png.len() <= JPEG_FALLBACK_ABOVE_BYTES, "{} bytes", png.len());
            let (_, forced) = bake_page_above(&png, Some(4.0), Orientation::Clockwise90, 0).unwrap();
            assert_eq!(forced, BakedEncoding::Jpeg, "JPEG is the smaller encoding of this page");
            let (bytes, kept) = bake_page(&png, Some(4.0), Orientation::Clockwise90).unwrap();
            assert_eq!(kept, BakedEncoding::Png, "under the threshold a page stays lossless");
            assert!(bytes.starts_with(PNG_SIGNATURE));
        }

        #[test]
        fn a_large_turned_page_files_as_jpeg_only_because_it_is_over_the_threshold() {
            // The reverse of the test above: the same large page keeps PNG when
            // the threshold is out of reach, and goes to JPEG at the default.
            let png = encode_png(&photographic_page(false)).unwrap();
            let (_, kept) = bake_page(&png, None, Orientation::Clockwise90).unwrap();
            assert_eq!(kept, BakedEncoding::Jpeg);
            let (_, unreachable) = bake_page_above(&png, None, Orientation::Clockwise90, usize::MAX).unwrap();
            assert_eq!(unreachable, BakedEncoding::Png);
        }

        #[test]
        fn a_failed_jpeg_encode_keeps_the_png_rather_than_failing_the_page() {
            // the JPEG is an optimisation; an encoder that refuses a
            // page (a side over 65,535 px) must not stop the bake.
            let png = encode_png(&small_grain_page()).unwrap();
            let refuse = |_: &DynamicImage| -> Result<Vec<u8>, ImageOpError> {
                Err(ImageOpError::Encode {
                    detail: "forced".to_owned(),
                })
            };
            let (bytes, kept) = bake_page_with(
                &png,
                None,
                Some(4.0),
                Orientation::Clockwise90,
                Background::Light,
                0,
                &refuse,
            )
            .unwrap();
            assert_eq!(kept, BakedEncoding::Png);
            assert_eq!(
                bytes,
                bake_with_deskew(&png, Some(4.0), Orientation::Clockwise90).unwrap()
            );
            let (untouched, as_captured) =
                bake_page_with(&png, None, None, Orientation::Upright, Background::Light, 0, &refuse).unwrap();
            assert_eq!((untouched, as_captured), (png, BakedEncoding::AsCaptured));
        }

        #[test]
        fn a_turned_jpeg_capture_is_not_given_a_second_jpeg_generation() {
            // a JPEG capture (the `WIA_TRANSFER_FORMAT` opt-in) that
            // is turned decodes once already; re-encoding it as JPEG would lose
            // detail a second time. It files as the lossless PNG it filed as
            // before, whatever the threshold.
            let jpeg = encode_jpeg(&small_grain_page(), JPEG_QUALITY).unwrap();
            let (bytes, kept) = bake_page_above(&jpeg, Some(4.0), Orientation::Clockwise90, 0).unwrap();
            assert_eq!(kept, BakedEncoding::Png);
            assert!(bytes.starts_with(PNG_SIGNATURE));
        }
    }
}
