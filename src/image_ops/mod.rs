//! Tidy a scanned page: crop it to the document, turn it, straighten it.
//!
//! Scanners hand back more than the page. A sheet-fed scanner pads a short
//! sheet out to its full scan length, a card arrives skewed, a page goes in
//! upside down. Narrowing the scan window on the device is not the fix (it
//! jams rigid cards), so the page is trimmed and turned here, after capture.
//!
//! * [`crop_to_document`] trims to the document, given the scanner's
//!   [`Background`].
//! * [`rotate`] turns by quarter turns, losslessly; [`rotate_degrees`] turns
//!   by any angle.
//! * [`estimate_skew`] / [`deskew_document`] measure and correct a small skew
//!   from the page's own text lines; [`estimate_orientation`] suggests which
//!   way up a page of text is.
//! * [`tidy_page`] does the usual sequence on encoded bytes.
//!
//! Everything works on [`image::DynamicImage`]; [`decode`] and [`encode_png`]
//! are the way in and out.

use std::io::Cursor;

use image::{
    DynamicImage,
    GrayAlphaImage,
    GrayImage,
    ImageFormat,
    Luma,
    RgbImage,
    RgbaImage,
    imageops::FilterType,
};
use thiserror::Error;

mod bake;
mod import;
mod scale;
mod whiten;

pub use bake::*;
pub use import::*;
pub use scale::*;
pub use whiten::*;

pub use crate::orientation::{
    AxisEvidence,
    OrientationEstimate,
    WORKING_LONG_EDGE as ORIENTATION_WORKING_EDGE,
    estimate_orientation,
};

/// Sampling stride for content detection.
///
/// A full-page 300 dpi capture is 11.8M pixels; visiting every one costs real
/// time in a debug build for no benefit, since [`MARGIN_PX`] is wider than the
/// error this introduces.
const STEP: u32 = 4;

/// Padding added around detected content, in pixels.
///
/// Generous on purpose: clipping a document's own edge is a data loss, whereas
/// a few millimetres of retained margin costs almost nothing after compression.
pub const MARGIN_PX: u32 = 24;

/// A page's quarter-turn orientation.
///
/// An application can carry this as metadata while a page is being reviewed
/// (drawing the preview turned) and turn the pixels once, with [`rotate`],
/// when the page is saved: a turn is then instant, lossless and undoable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Orientation {
    /// As captured.
    #[default]
    Upright,
    /// A quarter turn clockwise from the capture.
    Clockwise90,
    /// Half a turn from the capture.
    UpsideDown,
    /// A quarter turn anticlockwise from the capture (three clockwise).
    Anticlockwise90,
}

impl Orientation {
    /// The orientation after one more quarter turn clockwise.
    #[must_use]
    pub const fn turned_right(self) -> Self {
        match self {
            Self::Upright => Self::Clockwise90,
            Self::Clockwise90 => Self::UpsideDown,
            Self::UpsideDown => Self::Anticlockwise90,
            Self::Anticlockwise90 => Self::Upright,
        }
    }

    /// The orientation after one more quarter turn anticlockwise.
    #[must_use]
    pub const fn turned_left(self) -> Self {
        match self {
            Self::Upright => Self::Anticlockwise90,
            Self::Anticlockwise90 => Self::UpsideDown,
            Self::UpsideDown => Self::Clockwise90,
            Self::Clockwise90 => Self::Upright,
        }
    }

    /// Degrees clockwise from the capture: 0, 90, 180 or 270.
    #[must_use]
    pub const fn degrees_clockwise(self) -> u32 {
        match self {
            Self::Upright => 0,
            Self::Clockwise90 => 90,
            Self::UpsideDown => 180,
            Self::Anticlockwise90 => 270,
        }
    }

    /// Whether width and height trade places at this orientation.
    ///
    /// The one fact the strip layout needs: a rotated portrait page occupies a
    /// landscape rect, and `egui::Image::rotate` does not change the rect it
    /// is given.
    #[must_use]
    pub const fn swaps_axes(self) -> bool {
        matches!(self, Self::Clockwise90 | Self::Anticlockwise90)
    }
}

/// How far below pure white a sample must fall to count as content.
///
/// Scanner white is not 255 — paper, backing and illumination put a clean page
/// in the high 240s — so a tolerance below about 8 detects paper texture as
/// content and crops nothing.
pub const DEFAULT_TOLERANCE: u8 = 24;

/// Height of the inexpensive working copy used by [`estimate_skew`].
///
/// This matches CoreServer's measured page-quality pipeline. Full scanner
/// resolution adds work but no useful angular precision to the projection
/// profile.
const SKEW_WORKING_HEIGHT: u32 = 1_000;

/// Largest feeder skew considered. A page beyond this is an orientation or
/// loading problem, not a small ADF misfeed.
///
/// Eight, not the five it was designed at (corpus study D3): a feeder skew
/// between five and eight degrees was pinned at the sweep's edge and never
/// offered. Measured on the 400-page corpus: 33 coarse angles against 21 cost
/// about 15% more estimate time (623 to 716 ms a page in a debug build) and
/// change no offer. The page that prompted it, the Epson's `100dpi-23.png`, is
/// a printer test page skewed about 13 degrees whose printed pattern is itself
/// diagonal: its projection keeps rising to the edge of even a 15-degree sweep,
/// so it stays unoffered (honestly: the edge is marked unconfident).
const SKEW_RANGE_DEGREES: f32 = 8.0;

/// Coarse and fine steps from the measured CoreServer projection pipeline.
const SKEW_COARSE_STEP_DEGREES: f32 = 0.5;
const SKEW_FINE_STEP_DEGREES: f32 = 0.05;

/// A score peak this far above the median is evidence of real text lines.
/// Photos, blank backs and diagrams have flat profiles and must not be turned.
pub const DESKEW_CONFIDENCE_RATIO: f32 = 1.5;

/// Ignore sub-degree estimates. On a measured corpus of office pages, real feeder
/// defects start above this boundary while ordinary scanner noise does not.
pub const DESKEW_MIN_ANGLE_DEGREES: f32 = 1.0;

/// A projection-profile estimate of the counter-clockwise turn which would
/// straighten a page.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkewEstimate {
    /// Degrees counter-clockwise to apply to the captured pixels.
    pub angle_degrees: f32,
    /// Best projection score divided by the median coarse-sweep score.
    pub confidence: f32,
}

impl SkewEstimate {
    /// Whether the estimate clears both the text-line confidence gate and the
    /// measured one-degree correction boundary.
    #[must_use]
    pub fn should_correct(self) -> bool {
        self.confidence >= DESKEW_CONFIDENCE_RATIO
            && self.angle_degrees.abs() >= DESKEW_MIN_ANGLE_DEGREES
            && self.angle_degrees.abs() < SKEW_RANGE_DEGREES
    }
}

/// Why an image operation could not be completed.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ImageOpError {
    /// The captured bytes could not be decoded as an image.
    #[error("the captured page could not be decoded: {detail}")]
    Decode {
        /// Decoder error text.
        detail: String,
    },
    /// The processed image could not be re-encoded.
    #[error("the processed page could not be encoded: {detail}")]
    Encode {
        /// Encoder error text.
        detail: String,
    },
}

/// Decode captured bytes into an image.
///
/// # Errors
/// [`ImageOpError::Decode`] when the bytes are not a supported image.
pub fn decode(bytes: &[u8]) -> Result<DynamicImage, ImageOpError> {
    image::load_from_memory(bytes).map_err(|err| ImageOpError::Decode {
        detail: err.to_string(),
    })
}

/// Encode an image as PNG.
///
/// # Errors
/// [`ImageOpError::Encode`] when the encoder fails.
pub fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, ImageOpError> {
    let mut bytes = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .map_err(|err| ImageOpError::Encode {
            detail: err.to_string(),
        })?;
    Ok(bytes)
}

/// Turn an image to `orientation`; `Upright` is a plain copy.
///
/// [`Orientation::Clockwise90`] is a *visually* clockwise turn — the top edge
/// becomes the right edge — which is also what the `image` crate's `rotate90`
/// means, but the tests pin the pixel positions rather than trust either name.
///
/// This goes through the [`DynamicImage`] rotate methods rather than calling
/// `image::imageops::rotate90` on the image directly. The free function
/// accepts any `GenericImageView`, and a `DynamicImage` views as `Rgba<u8>`,
/// so a gray document page would come back as RGBA at four times the size;
/// the inherent methods run the same `imageops` code per variant and keep the
/// capture's color type.
#[must_use]
pub fn rotate(image: &DynamicImage, orientation: Orientation) -> DynamicImage {
    match orientation {
        Orientation::Upright => image.clone(),
        Orientation::Clockwise90 => image.rotate90(),
        Orientation::UpsideDown => image.rotate180(),
        Orientation::Anticlockwise90 => image.rotate270(),
    }
}

/// Mean darkness (white = 0) for every row of a grayscale page.
fn row_profile(gray: &GrayImage) -> Vec<f64> {
    let width = gray.width();
    if width == 0 {
        return vec![0.0; usize::try_from(gray.height()).unwrap_or(0)];
    }
    gray.rows()
        .map(|row| {
            let ink = row.map(|pixel| u64::from(u8::MAX - pixel.0[0])).sum::<u64>();
            ink as f64 / f64::from(width)
        })
        .collect()
}

/// Discard a scanner's empty legal-length tail from the estimator only.
///
/// This is not an archive crop. It prevents blank rows from diluting the
/// projection peak, matching CoreServer's page-quality implementation.
fn skew_content_rows(gray: &GrayImage) -> GrayImage {
    let profile = row_profile(gray);
    let Some(first) = profile.iter().position(|ink| *ink >= 1.0) else {
        return gray.clone();
    };
    let Some(last) = profile.iter().rposition(|ink| *ink >= 1.0) else {
        return gray.clone();
    };
    let padding = gray.height().saturating_mul(2) / 100;
    let top = u32::try_from(first).unwrap_or(0).saturating_sub(padding);
    let bottom = u32::try_from(last)
        .unwrap_or(gray.height().saturating_sub(1))
        .saturating_add(padding)
        .saturating_add(1)
        .min(gray.height());
    if bottom.saturating_sub(top) < gray.height() / 10 {
        return gray.clone();
    }
    image::imageops::crop_imm(gray, 0, top, gray.width(), bottom - top).to_image()
}

/// A same-sized, counter-clockwise rotation of a page, sampled one
/// destination pixel at a time with white beyond the original canvas.
///
/// The angle's sine and cosine and the page's centre are worked out once per
/// angle rather than once per pixel, as they were until corpus study D3; the
/// per-pixel arithmetic is unchanged, in the same order, so every estimate is
/// bit-for-bit what it was (four corpus pages timed before and after agree
/// to the thousandth in angle and confidence).
struct RotatedSampler<'a> {
    gray: &'a GrayImage,
    sin: f64,
    cos: f64,
    center_x: f64,
    center_y: f64,
    max_x: f64,
    max_y: f64,
}

impl<'a> RotatedSampler<'a> {
    fn new(gray: &'a GrayImage, angle_degrees: f32) -> Self {
        let radians = f64::from(angle_degrees).to_radians();
        let (sin, cos) = radians.sin_cos();
        Self {
            gray,
            sin,
            cos,
            center_x: (f64::from(gray.width()) - 1.0) / 2.0,
            center_y: (f64::from(gray.height()) - 1.0) / 2.0,
            max_x: f64::from(gray.width().saturating_sub(1)),
            max_y: f64::from(gray.height().saturating_sub(1)),
        }
    }

    /// The rotated page's luma at destination pixel (`x`, `y`).
    #[expect(
        clippy::suboptimal_flops,
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the projection's arithmetic exactly as it was, so every skew estimate stays \
                  bit-for-bit (a fused multiply-add rounds differently); the casts floor a \
                  coordinate already checked to lie inside the page"
    )]
    fn luma(&self, x: u32, y: u32) -> f64 {
        let gray = self.gray;
        let dx = f64::from(x) - self.center_x;
        let dy = f64::from(y) - self.center_y;
        // Inverse map for a visual counter-clockwise turn in image coordinates
        // (where y grows down the screen).
        let source_x = self.cos * dx - self.sin * dy + self.center_x;
        let source_y = self.sin * dx + self.cos * dy + self.center_y;
        if source_x < 0.0 || source_y < 0.0 || source_x > self.max_x || source_y > self.max_y {
            return 255.0;
        }
        let x0 = source_x.floor() as u32;
        let y0 = source_y.floor() as u32;
        let x1 = x0.saturating_add(1).min(gray.width().saturating_sub(1));
        let y1 = y0.saturating_add(1).min(gray.height().saturating_sub(1));
        let tx = source_x - f64::from(x0);
        let ty = source_y - f64::from(y0);
        let top = f64::from(gray.get_pixel(x0, y0).0[0]) * (1.0 - tx) + f64::from(gray.get_pixel(x1, y0).0[0]) * tx;
        let bottom = f64::from(gray.get_pixel(x0, y1).0[0]) * (1.0 - tx) + f64::from(gray.get_pixel(x1, y1).0[0]) * tx;
        top * (1.0 - ty) + bottom * ty
    }
}

/// Variance of the rotated page's row-ink projection.
fn projection_score(gray: &GrayImage, angle_degrees: f32) -> f64 {
    if gray.width() == 0 || gray.height() < 2 {
        return 0.0;
    }
    let sampler = RotatedSampler::new(gray, angle_degrees);
    let mut profile = Vec::with_capacity(usize::try_from(gray.height()).unwrap_or(0));
    for y in 0..gray.height() {
        let mut ink = 0.0;
        for x in 0..gray.width() {
            ink += 255.0 - sampler.luma(x, y);
        }
        profile.push(ink / f64::from(gray.width()));
    }
    let mean = profile.iter().sum::<f64>() / profile.len() as f64;
    profile
        .iter()
        .map(|value| {
            let delta = value - mean;
            delta * delta
        })
        .sum::<f64>()
        / profile.len() as f64
}

/// Estimate the small counter-clockwise turn that straightens a document.
///
/// A projection-profile estimate from the page's lines of text (after Postl,
/// as in Leptonica): a roughly 1,000-pixel working copy, a ±8°
/// coarse sweep (±5° in the server's design; widened for corpus study D3), a
/// 0.05° refinement, and confidence as best/median. The edge of the sweep is
/// deliberately marked unconfident because its true peak is outside the
/// range.
#[must_use]
pub fn estimate_skew(image: &DynamicImage) -> SkewEstimate {
    let gray = image.to_luma8();
    if gray.width() == 0 || gray.height() == 0 {
        return SkewEstimate::default();
    }
    let working = if gray.height() > SKEW_WORKING_HEIGHT {
        let width = ((u64::from(gray.width()) * u64::from(SKEW_WORKING_HEIGHT)) / u64::from(gray.height())).max(1);
        image::imageops::resize(
            &gray,
            u32::try_from(width).unwrap_or(u32::MAX),
            SKEW_WORKING_HEIGHT,
            FilterType::Triangle,
        )
    } else {
        gray
    };
    let working = skew_content_rows(&working);

    let coarse_count = ((SKEW_RANGE_DEGREES * 2.0 / SKEW_COARSE_STEP_DEGREES).round() as usize) + 1;
    let mut coarse = Vec::with_capacity(coarse_count);
    for index in 0..coarse_count {
        let angle = -SKEW_RANGE_DEGREES + index as f32 * SKEW_COARSE_STEP_DEGREES;
        coarse.push((angle, projection_score(&working, angle)));
    }
    let Some(&(best_coarse, best_score)) = coarse.iter().max_by(|left, right| left.1.total_cmp(&right.1)) else {
        return SkewEstimate::default();
    };
    let mut ordered = coarse.iter().map(|(_, score)| *score).collect::<Vec<_>>();
    ordered.sort_by(f64::total_cmp);
    let median = ordered[ordered.len() / 2];
    let mut confidence = if median > 0.0 { best_score / median } else { 0.0 };
    if (best_coarse.abs() - SKEW_RANGE_DEGREES).abs() < f32::EPSILON {
        confidence = confidence.min(1.0);
    }

    let fine_count = ((SKEW_COARSE_STEP_DEGREES * 2.0 / SKEW_FINE_STEP_DEGREES).round() as usize) + 1;
    let mut best_angle = best_coarse;
    let mut best_fine_score = f64::NEG_INFINITY;
    for index in 0..fine_count {
        let angle = best_coarse - SKEW_COARSE_STEP_DEGREES + index as f32 * SKEW_FINE_STEP_DEGREES;
        let score = projection_score(&working, angle);
        if score > best_fine_score {
            best_angle = angle;
            best_fine_score = score;
        }
    }
    if best_angle.abs() < f32::EPSILON {
        best_angle = 0.0;
    }
    SkewEstimate {
        angle_degrees: (best_angle * 100.0).round() / 100.0,
        confidence: ((confidence as f32) * 1_000.0).round() / 1_000.0,
    }
}

/// Rotate packed 8-bit pixels by a small arbitrary angle on an expanded white
/// canvas. Expansion prevents a correction from clipping the page's content.
fn rotate_packed_8(
    source: &[u8],
    width: u32,
    height: u32,
    channels: usize,
    fill: &[u8],
    angle_degrees: f32,
) -> (Vec<u8>, u32, u32) {
    let radians = f64::from(angle_degrees).to_radians();
    let (sin, cos) = radians.sin_cos();
    let output_width = (f64::from(width) * cos.abs() + f64::from(height) * sin.abs())
        .ceil()
        .max(1.0) as u32;
    let output_height = (f64::from(width) * sin.abs() + f64::from(height) * cos.abs())
        .ceil()
        .max(1.0) as u32;
    let output_len = usize::try_from(output_width)
        .unwrap_or(0)
        .saturating_mul(usize::try_from(output_height).unwrap_or(0))
        .saturating_mul(channels);
    let mut output = vec![0_u8; output_len];
    let source_center_x = (f64::from(width) - 1.0) / 2.0;
    let source_center_y = (f64::from(height) - 1.0) / 2.0;
    let output_center_x = (f64::from(output_width) - 1.0) / 2.0;
    let output_center_y = (f64::from(output_height) - 1.0) / 2.0;
    let source_width = usize::try_from(width).unwrap_or(0);

    for y in 0..output_height {
        for x in 0..output_width {
            let dx = f64::from(x) - output_center_x;
            let dy = f64::from(y) - output_center_y;
            let source_x = cos * dx - sin * dy + source_center_x;
            let source_y = sin * dx + cos * dy + source_center_y;
            let output_index = (usize::try_from(y)
                .unwrap_or(0)
                .saturating_mul(usize::try_from(output_width).unwrap_or(0))
                .saturating_add(usize::try_from(x).unwrap_or(0)))
            .saturating_mul(channels);
            if source_x < 0.0
                || source_y < 0.0
                || source_x > f64::from(width.saturating_sub(1))
                || source_y > f64::from(height.saturating_sub(1))
            {
                output[output_index..output_index + channels].copy_from_slice(fill);
                continue;
            }
            let x0 = source_x.floor() as usize;
            let y0 = source_y.floor() as usize;
            let x1 = x0.saturating_add(1).min(source_width.saturating_sub(1));
            let y1 = y0
                .saturating_add(1)
                .min(usize::try_from(height).unwrap_or(1).saturating_sub(1));
            let tx = source_x - x0 as f64;
            let ty = source_y - y0 as f64;
            for channel in 0..channels {
                let at = |sx: usize, sy: usize| f64::from(source[(sy * source_width + sx) * channels + channel]);
                let top = at(x0, y0) * (1.0 - tx) + at(x1, y0) * tx;
                let bottom = at(x0, y1) * (1.0 - tx) + at(x1, y1) * tx;
                output[output_index + channel] = (top * (1.0 - ty) + bottom * ty).round() as u8;
            }
        }
    }
    (output, output_width, output_height)
}

/// Apply a small arbitrary-angle correction, expanding with opaque white.
///
/// White is right for a page scanned against a white backing. A page on a
/// black backing wants
/// [`apply_deskew_filled`], or its four new corners come out as white wedges
/// against the black it was scanned on.
#[must_use]
pub fn apply_deskew(image: &DynamicImage, angle_degrees: f32) -> DynamicImage {
    apply_deskew_filled(image, angle_degrees, Background::Light)
}

/// [`apply_deskew`] with the new corners filled to match `fill`: opaque white
/// for [`Background::Light`], opaque black for [`Background::Dark`].
///
/// The fill is a backing, not a colour, on purpose: the only honest thing to
/// put where the scanner saw nothing is more of what it saw around the page.
#[must_use]
pub fn apply_deskew_filled(image: &DynamicImage, angle_degrees: f32, fill: Background) -> DynamicImage {
    let level = fill.level();
    apply_deskew_colored(image, angle_degrees, [level, level, level])
}

/// [`apply_deskew`] with the new corners filled with one opaque colour, for a
/// backing whose colour was measured ([`measure_backing`]). A gray image takes
/// the colour's luma.
#[must_use]
pub fn apply_deskew_colored(image: &DynamicImage, angle_degrees: f32, fill: [u8; 3]) -> DynamicImage {
    let [red, green, blue] = fill;
    let level = luma_of(fill);
    macro_rules! turn {
        ($buffer:expr, $channels:expr, $fill:expr, $variant:ident, $type:ty) => {{
            let source = $buffer;
            let (pixels, width, height) = rotate_packed_8(
                source.as_raw(),
                source.width(),
                source.height(),
                $channels,
                $fill,
                angle_degrees,
            );
            DynamicImage::$variant(<$type>::from_raw(width, height, pixels).expect("deskew buffer dimensions match"))
        }};
    }
    match image {
        DynamicImage::ImageLuma8(buffer) => turn!(buffer, 1, &[level], ImageLuma8, GrayImage),
        DynamicImage::ImageLumaA8(buffer) => turn!(buffer, 2, &[level, 255], ImageLumaA8, GrayAlphaImage),
        DynamicImage::ImageRgb8(buffer) => turn!(buffer, 3, &[red, green, blue], ImageRgb8, RgbImage),
        DynamicImage::ImageRgba8(buffer) => turn!(buffer, 4, &[red, green, blue, 255], ImageRgba8, RgbaImage),
        _ => {
            let buffer = image.to_rgba8();
            turn!(&buffer, 4, &[red, green, blue, 255], ImageRgba8, RgbaImage)
        }
    }
}

/// Rec. 601 luma of an RGB colour, the weighting `image` uses for `to_luma8`.
fn luma_of([red, green, blue]: [u8; 3]) -> u8 {
    let weighted = u32::from(red) * 299 + u32::from(green) * 587 + u32::from(blue) * 114;
    u8::try_from((weighted + 500) / 1000).unwrap_or(u8::MAX)
}

/// Pixel dimensions of an expanded arbitrary-angle turn.
#[must_use]
pub fn deskewed_pixel_size(size: [u32; 2], angle_degrees: f32) -> [u32; 2] {
    let [width, height] = size;
    let radians = f64::from(angle_degrees).to_radians();
    let (sin, cos) = radians.sin_cos();
    [
        (f64::from(width) * cos.abs() + f64::from(height) * sin.abs())
            .ceil()
            .max(1.0) as u32,
        (f64::from(width) * sin.abs() + f64::from(height) * cos.abs())
            .ceil()
            .max(1.0) as u32,
    ]
}

/// Straighten a document only when the measured estimate is trustworthy.
///
/// Returns the estimate even for a no-op so callers can time and audit the
/// decision without re-running the sweep. Blank pages, photos, diagrams,
/// sub-degree noise and estimates at the edge of the supported range are
/// returned pixel-for-pixel unchanged.
#[must_use]
pub fn deskew_document(image: &DynamicImage) -> (DynamicImage, SkewEstimate) {
    let estimate = estimate_skew(image);
    let corrected = if estimate.should_correct() {
        apply_deskew(image, estimate.angle_degrees)
    } else {
        image.clone()
    };
    (corrected, estimate)
}

/// The bounding box of non-white content, as `(x, y, width, height)`.
///
/// Returns [`None`] for a page with nothing on it — a blank duplex backside is
/// the common case, and reporting a zero-area rectangle would invite callers to
/// crop it to nothing.
#[must_use]
pub fn content_bounds(image: &DynamicImage, tolerance: u8) -> Option<(u32, u32, u32, u32)> {
    content_bounds_every(image, tolerance, STEP)
}

/// [`content_bounds`] visiting every `step`-th pixel of every `step`-th row. A stroke thinner
/// than `step` that lies between the sampled rows and columns is never seen, so a caller whose
/// image is small and whose edges matter (a signature's underline flourish) passes `1`.
#[must_use]
pub fn content_bounds_every(image: &DynamicImage, tolerance: u8, step: u32) -> Option<(u32, u32, u32, u32)> {
    let step = usize::try_from(step.max(1)).unwrap_or(1);
    let gray = image.to_luma8();
    let (width, height) = (gray.width(), gray.height());
    if width == 0 || height == 0 {
        return None;
    }

    let threshold = u16::from(u8::MAX).saturating_sub(u16::from(tolerance));

    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0_u32;
    let mut max_y = 0_u32;
    let mut found = false;

    for y in (0..height).step_by(step) {
        for x in (0..width).step_by(step) {
            let Luma([value]) = *gray.get_pixel(x, y);
            if u16::from(value) >= threshold {
                continue;
            }
            found = true;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }

    if !found {
        return None;
    }

    let left = min_x.saturating_sub(MARGIN_PX);
    let top = min_y.saturating_sub(MARGIN_PX);
    let right = max_x.saturating_add(MARGIN_PX).min(width.saturating_sub(1));
    let bottom = max_y.saturating_add(MARGIN_PX).min(height.saturating_sub(1));

    Some((
        left,
        top,
        right.saturating_sub(left).saturating_add(1),
        bottom.saturating_sub(top).saturating_add(1),
    ))
}

/// Trim a capture to its content, or return it unchanged when it is blank.
///
/// Never returns an empty image: a blank page stays whole so the operator sees
/// what the scanner actually produced rather than a zero-pixel mystery.
#[must_use]
pub fn crop_to_content(image: &DynamicImage, tolerance: u8) -> DynamicImage {
    match content_bounds(image, tolerance) {
        Some((x, y, width, height)) if width > 0 && height > 0 => image.crop_imm(x, y, width, height),
        _ => image.clone(),
    }
}

// --- The scanner's backing (2026-12-14) ---------------------------------------
//
// Everything above assumed white paper on a white backing. The Ambir nScan
// 690gt, a duplex card scanner, has a BLACK backing and over-feeds: a card
// arrives as a light rectangle with up to 1.3 in of black above or below it
// and black down both sides. Measured on sixteen pages from that scanner (one
// laminated card, Gray and Color at 100, 200, 300 and 600 dpi, both sides):
//
// * the backing reads 0-8 with 99% of its border under 33, but single specks reach 147, so "any
//   sample that is not black" boxes the whole frame;
// * the card's own paper reads 174-185, *below* the 200 a white-backed page calls ink;
// * the clear laminate around the card reads 0-5 on one side and 7-16 on the other, line by line,
//   and it ends 0.17-0.28 in from the card.

/// What a capture shows where there is no document: the scanner's backing.
///
/// A property of the **scanner**, which the caller knows and passes in; no
/// function here guesses it from a page. A white-backed page printed dark to
/// its edges and a card on a black backing can be the same pixels, and the two
/// sides of one card can look different (the front starts at the card's
/// leading edge, the back has black above it).
///
/// `Light` is the default because it is what every function here assumed
/// before 2026-12-14 and what every flatbed and document feeder measured so
/// far delivers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Background {
    /// White, or near it: content is whatever is darker.
    #[default]
    Light,
    /// Black, or near it: the document is whatever is lighter.
    Dark,
    /// Whatever one even colour the frame's own left and right edges are
    /// ([`measure_backing`]): the sheet is the solid region that differs from
    /// it, and rows of one flat colour above and below are driver padding.
    /// Nothing is assumed about the colour, so this suits the gray backings
    /// most sheet-fed scanners have (an Epson ES-500W, a Brother ADS-2700W)
    /// without being told which gray. Edges that measure black get the
    /// [`Self::Dark`] rules, and white edges, or none even enough to measure,
    /// the [`Self::Light`] ones: see [`frame_backing`].
    Measured,
}

impl Background {
    /// The backing's own level: what a straighten fills its new corners with.
    const fn level(self) -> u8 {
        match self {
            Self::Light => u8::MAX,
            Self::Dark => 0,
            // Only a stand-in for a frame nothing could be measured on.
            Self::Measured => u8::MAX,
        }
    }
}

/// How far above pure black a sample must rise to count as the document's
/// light body on a [`Background::Dark`] capture.
///
/// Not [`DEFAULT_TOLERANCE`]: at 24 to 40 the laminate's edge glints count in
/// some modes and not in others. From 48 to 160 every one of the sixteen
/// measured pages boxes the card alone
/// (`the_box_is_stable_over_a_range_of_tolerances`). 64 is taken from the low
/// end of that range on purpose: the higher this is, the darker a card can be
/// before it is not seen at all.
pub const DARK_TOLERANCE: u8 = 64;

/// On a dark backing, a line belongs to the document's light body only when at
/// least one in this many of its samples does.
///
/// A white-backed page needs one sample (a signature's flourish is a few
/// pixels and must be kept). A black backing is not clean: dust and sensor
/// specks reach 147 on the measured pages, and one of them anywhere would
/// stretch the box to it. A sixteenth of the line is far more than a speck
/// and far less than any document. What it misses, a skewed corner's tip or
/// sparse light print on a dark band, is what the extension and the margin
/// are for.
const DARK_LINE_SHARE: usize = 16;

/// How far above the backing's own level a sample must be for its line to be
/// taken for a dark-printed part of the document, beyond its light body.
///
/// Measured on the sixteen pages: at 12 and 16 the box runs up to 0.4 in out
/// over the laminate and the backing's lighter side on some pages and not
/// others; at 20 and 24 it moves 0.08 in at most on any of them, always over
/// the card's own edge.
const DARK_BAND_RISE: u8 = 20;

/// One in this many of a line's samples must be [`DARK_BAND_RISE`] above the
/// backing for the box to be extended over it.
///
/// Read across the light body only, so a skewed band or one that does not
/// run the card's full width still counts. Far more than dust, which is about
/// one sample in a hundred.
const DARK_BAND_SHARE: usize = 8;

/// A patch of touching light samples outside the light body is part of the
/// document when it holds at least the lattice's width over this many samples,
/// and never fewer than [`DARK_MARK_MIN`].
///
/// It is a logo or a line of print on a band too black to be told from the
/// backing: the print can be seen where the band cannot. Scaled by the frame's
/// width because a speck covers more samples at a higher resolution. On the
/// sixteen measured pages the largest patch out there is 12 samples where this
/// asks for 20 (600 dpi), 4 where it asks for 10 (300), and 1 where it asks
/// for 6 (200); at 100 dpi there is none.
const DARK_MARK_SHARE: usize = 32;

/// The fewest samples [`DARK_MARK_SHARE`] ever asks for.
const DARK_MARK_MIN: usize = 4;

/// The light body is judged for print in a grid of this many tiles each way.
///
/// One short line of print is under 2% of a whole card, less than dust puts on
/// a blank sheet, but it is a good part of the tile it runs through. On the
/// sixteen measured pages a tile of bare paper reads 0.7% at most and the
/// densest tile of the lightest side 17%.
const DARK_TILES: usize = 8;

/// The margin kept around a document on a dark backing, in hundredths of an
/// inch.
///
/// A physical size, so the same card trims to the same size at every
/// resolution, and wider than the light rule's on purpose: it is all that
/// keeps what cannot be told from the backing, a clear laminate or a band
/// printed as black as the scanner's own. The measured laminate's outer edge
/// is at most 0.28 in from the card's body, on any side of any of the sixteen
/// pages.
const DARK_MARGIN_HUNDREDTHS: u32 = 30;

/// The resolution [`dark_margin_px`] assumes when none is known: the highest
/// a card scanner here delivers, so the margin is never *less* than the
/// intended size. At 100 dpi that leaves the frame nearly whole, which is the
/// harmless way to be wrong.
const DARK_MARGIN_ASSUMED_DPI: u32 = 600;

/// A light body narrower or shorter than one in this many of the frame's
/// width is not trusted to be the document.
///
/// It is more likely the one light patch on a dark card (a photograph, a
/// logo), and trimming to it would file a piece of a card. The frame's width
/// is the yardstick in both directions because the scanner fixes it, while an
/// over-feeding one varies the height.
const DARK_BODY_MIN_SHARE: usize = 4;

/// The darkest the paper of a side may read and still be judged for ink.
///
/// The scanner's white reads 174-185. A side whose commonest light level is
/// well under that is printed ground, not bare paper, however even it is.
const DARK_PAPER_MIN: u32 = 150;

/// The margin, in pixels, kept around a document trimmed on a dark backing at
/// `dpi`.
///
/// It is [`DARK_MARGIN_HUNDREDTHS`] of an inch, and never less than the
/// [`MARGIN_PX`] every other trim keeps. An unknown (or zero) resolution gets
/// the margin of [`DARK_MARGIN_ASSUMED_DPI`].
#[must_use]
pub fn dark_margin_px(dpi: Option<u32>) -> u32 {
    let dpi = dpi.filter(|dpi| *dpi > 0).unwrap_or(DARK_MARGIN_ASSUMED_DPI);
    (dpi.saturating_mul(DARK_MARGIN_HUNDREDTHS) / 100).max(MARGIN_PX)
}

/// A run of sampled lines, both ends included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    first: usize,
    last: usize,
}

impl Span {
    const fn len(self) -> usize {
        self.last.saturating_sub(self.first).saturating_add(1)
    }

    fn holds(self, line: usize) -> bool {
        (self.first..=self.last).contains(&line)
    }

    /// The shortest span covering both.
    fn covering(self, other: Self) -> Self {
        Self {
            first: self.first.min(other.first),
            last: self.last.max(other.last),
        }
    }

    /// The part of `line` this span covers.
    fn of(self, line: &[u8]) -> &[u8] {
        line.get(self.first..=self.last).unwrap_or_default()
    }
}

/// Every [`STEP`]-th pixel of every [`STEP`]-th row of a gray page, as rows.
///
/// Columns are read by transposing it, so each rule below is written once, for
/// "a line", and asked in both directions.
struct Lattice {
    levels: Vec<u8>,
    width: usize,
}

impl Lattice {
    /// Both directions of `gray`: its rows, and its columns as rows.
    fn both_ways(gray: &GrayImage) -> Option<(Self, Self)> {
        let step = usize::try_from(STEP).unwrap_or(1);
        let width = usize::try_from(gray.width()).ok().filter(|width| *width > 0)?;
        let levels: Vec<u8> = gray
            .as_raw()
            .chunks_exact(width)
            .step_by(step)
            .flat_map(|row| row.iter().copied().step_by(step))
            .collect();
        let rows = Self {
            levels,
            width: width.div_ceil(step),
        };
        let height = rows.lines().len();
        if height == 0 {
            return None;
        }
        let columns = Self {
            levels: (0..rows.width)
                .flat_map(|column| rows.levels.iter().copied().skip(column).step_by(rows.width))
                .collect(),
            width: height,
        };
        Some((rows, columns))
    }

    fn lines(&self) -> std::slice::ChunksExact<'_, u8> {
        self.levels.chunks_exact(self.width.max(1))
    }

    /// The first to the last line with enough samples over `tolerance` to be
    /// the document's light body ([`DARK_LINE_SHARE`], and never fewer than two).
    fn light_lines(&self, tolerance: u8) -> Option<Span> {
        let enough = self.width.checked_div(DARK_LINE_SHARE).unwrap_or(0).max(2);
        let mut light = self
            .lines()
            .enumerate()
            .filter(|(_, line)| line.iter().filter(|level| **level > tolerance).count() >= enough)
            .map(|(index, _)| index);
        let first = light.next()?;
        Some(Span {
            first,
            last: light.next_back().unwrap_or(first),
        })
    }

    /// `body` extended outwards, both ways, over the lines next to it that
    /// hold [`DARK_BAND_SHARE`] of samples above `level` within `across`.
    ///
    /// A break of up to a thirty-second of the body is stepped over (a black
    /// rule between a card's white and its dark header), and one longer ends
    /// the search.
    fn extend(&self, body: Span, across: Span, level: u8) -> Span {
        let gap = body.len() / 32;
        let belongs = |line: &[u8]| {
            let within = across.of(line);
            let raised = within.iter().filter(|value| **value > level).count();
            raised > 0 && raised.saturating_mul(DARK_BAND_SHARE) >= within.len()
        };
        let mut extended = body;
        for (index, line) in self.lines().enumerate().skip(body.last.saturating_add(1)) {
            if belongs(line) {
                extended.last = index;
            } else if index.saturating_sub(extended.last) > gap {
                break;
            }
        }
        for (index, line) in self.lines().enumerate().take(body.first).rev() {
            if belongs(line) {
                extended.first = index;
            } else if extended.first.saturating_sub(index) > gap {
                break;
            }
        }
        extended
    }

    /// The rows and columns covered by the patches of light that lie wholly
    /// outside `body` and are too large to be dust ([`DARK_MARK_SHARE`]).
    ///
    /// A patch that reaches into the body is the document's own edge or a
    /// skewed corner's tip, not a mark on a dark band. (A logo closer to the
    /// white than [`STEP`] pixels looks the same; the margin still keeps it.)
    fn marks_beyond(&self, body: (Span, Span)) -> Option<(Span, Span)> {
        let enough = self.width.checked_div(DARK_MARK_SHARE).unwrap_or(0).max(DARK_MARK_MIN);
        let in_body = |row: usize, column: usize| body.0.holds(row) && body.1.holds(column);
        let mut unseen: Vec<bool> = self.levels.iter().map(|level| *level > DARK_TOLERANCE).collect();
        let mut take = |row: usize, column: usize| {
            column < self.width
                && unseen
                    .get_mut(row.saturating_mul(self.width).saturating_add(column))
                    .is_some_and(std::mem::take)
        };
        let mut marks: Option<(Span, Span)> = None;
        for row in 0..self.lines().len() {
            for column in 0..self.width {
                if in_body(row, column) || !take(row, column) {
                    continue;
                }
                let at = |line: usize| Span {
                    first: line,
                    last: line,
                };
                let mut patch = (at(row), at(column));
                let mut samples = 0_usize;
                let mut reaches_body = false;
                let mut pending = vec![(row, column)];
                while let Some((row, column)) = pending.pop() {
                    samples = samples.saturating_add(1);
                    reaches_body |= in_body(row, column);
                    patch = (patch.0.covering(at(row)), patch.1.covering(at(column)));
                    for near_row in row.saturating_sub(1)..=row.saturating_add(1) {
                        for near_column in column.saturating_sub(1)..=column.saturating_add(1) {
                            if take(near_row, near_column) {
                                pending.push((near_row, near_column));
                            }
                        }
                    }
                }
                if samples >= enough && !reaches_body {
                    marks = Some(marks.map_or(patch, |(rows, columns)| {
                        (rows.covering(patch.0), columns.covering(patch.1))
                    }));
                }
            }
        }
        marks
    }

    /// The share of samples that carry a mark (darker than `ink_level`, or
    /// lighter than `light_level`) in the densest of the body's tiles
    /// ([`DARK_TILES`] each way).
    ///
    /// Each line is measured from its first paper sample to its last, so the
    /// backing beside a skewed document, and the dark edge where paper meets
    /// backing, are never counted. A two-degree skew would otherwise put about
    /// 8% of "ink" on a blank card.
    fn densest_marked_share(&self, lines: Span, across: Span, ink_level: u32, light_level: u32) -> f32 {
        let mut tiles = [Tile::default(); DARK_TILES * DARK_TILES];
        let tile_of = |index: usize, length: usize| index.saturating_mul(DARK_TILES).checked_div(length).unwrap_or(0);
        for (index, line) in self.lines().skip(lines.first).take(lines.len()).enumerate() {
            let line = across.of(line);
            let is_paper = |level: &u8| u32::from(*level) >= ink_level;
            let paper = line.iter().position(is_paper).zip(line.iter().rposition(is_paper));
            let row = tile_of(index, lines.len()).saturating_mul(DARK_TILES);
            for (position, level) in line.iter().enumerate() {
                let Some(tile) = tiles.get_mut(row.saturating_add(tile_of(position, line.len()))) else {
                    continue;
                };
                tile.samples = tile.samples.saturating_add(1);
                if paper.is_some_and(|(first, last)| (first..=last).contains(&position)) {
                    tile.measured = tile.measured.saturating_add(1);
                    if !is_paper(level) || u32::from(*level) > light_level {
                        tile.marked = tile.marked.saturating_add(1);
                    }
                }
            }
        }
        tiles.iter().map(Tile::marked_share).fold(0.0, f32::max)
    }
}

/// What one tile of the light body holds.
#[derive(Clone, Copy, Default)]
struct Tile {
    /// Every sample in it, backing included.
    samples: u32,
    /// Those between a line's first and last paper sample.
    measured: u32,
    /// The measured ones that are not bare paper.
    marked: u32,
}

impl Tile {
    /// Never of less than half a tile: the sliver of one that a skewed card's
    /// edge leaves would read dense on a single sample.
    fn marked_share(&self) -> f32 {
        share_of(self.marked, self.measured.max(self.samples / 2))
    }
}

/// `part` of `whole` as a fraction; zero when there is no whole.
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "a ratio between 0 and 1, narrowed for the page model"
)]
fn share_of(part: u32, whole: u32) -> f32 {
    if whole == 0 {
        return 0.0;
    }
    (f64::from(part) / f64::from(whole)) as f32
}

/// A document found on a dark backing, in lattice coordinates.
struct DarkDocument {
    /// The page's rows.
    rows: Lattice,
    /// The page's columns, as rows.
    columns: Lattice,
    /// The light body: its rows, and its columns.
    body: (Span, Span),
    /// The body, the dark-printed bands found against it, and the light marks
    /// found beyond it.
    whole: (Span, Span),
    /// Whether there is a light mark beyond the body ([`Lattice::marks_beyond`]).
    marked_beyond: bool,
}

impl DarkDocument {
    /// The document in `gray`, or [`None`] when there is none to be sure of:
    /// nothing light enough, or too little of it to be a document
    /// ([`DARK_BODY_MIN_SHARE`]).
    fn find(gray: &GrayImage) -> Option<Self> {
        let (rows, columns) = Lattice::both_ways(gray)?;
        let body = (rows.light_lines(DARK_TOLERANCE)?, columns.light_lines(DARK_TOLERANCE)?);
        let least = rows.width.checked_div(DARK_BODY_MIN_SHARE).unwrap_or(0);
        if body.0.len() < least || body.1.len() < least {
            return None;
        }

        // The backing's own level is the darkest tenth of what is not light:
        // low enough to be backing and not print, and above a lone zero.
        let mut dark: Vec<u8> = rows
            .levels
            .iter()
            .copied()
            .filter(|level| *level <= DARK_TOLERANCE)
            .collect();
        dark.sort_unstable();
        let backing = dark.get(dark.len() / 10).copied().unwrap_or(0);
        let level = backing.saturating_add(DARK_BAND_RISE);

        let whole_rows = rows.extend(body.0, body.1, level);
        let whole_columns = columns.extend(body.1, whole_rows, level);
        let bands = (whole_rows, whole_columns);
        let marks = rows.marks_beyond(body);
        Some(Self {
            rows,
            columns,
            body,
            whole: marks.map_or(bands, |marks| (bands.0.covering(marks.0), bands.1.covering(marks.1))),
            marked_beyond: marks.is_some(),
        })
    }

    /// The median of the body's light samples: what its paper reads.
    fn paper_level(&self) -> u32 {
        let (body_rows, body_columns) = self.body;
        let mut light: Vec<u8> = self
            .rows
            .lines()
            .skip(body_rows.first)
            .take(body_rows.len())
            .flat_map(|line| body_columns.of(line))
            .copied()
            .filter(|level| *level > DARK_TOLERANCE)
            .collect();
        light.sort_unstable();
        light.get(light.len() / 2).copied().map_or(0, u32::from)
    }

    /// How much of the document is a dark band beyond its light body, or zero
    /// when no side was extended by more than a sixteenth of the body.
    ///
    /// The card's own edge moves the box by up to a twenty-fifth on the
    /// measured pages, and that is a shadow, not print.
    fn band_share(&self) -> f32 {
        let is_band = |body: Span, whole: Span| {
            let added = body
                .first
                .saturating_sub(whole.first)
                .max(whole.last.saturating_sub(body.last));
            added.saturating_mul(16) > body.len()
        };
        if !is_band(self.body.0, self.whole.0) && !is_band(self.body.1, self.whole.1) {
            return 0.0;
        }
        let area =
            |(rows, columns): (Span, Span)| u32::try_from(rows.len().saturating_mul(columns.len())).unwrap_or(u32::MAX);
        let whole = area(self.whole);
        share_of(whole.saturating_sub(area(self.body)), whole)
    }
}

/// The document's light body on a dark backing, as `(x, y, width, height)`
/// with no margin: the rows and columns with enough samples over `tolerance`.
///
/// The first half of [`document_bounds_on_dark`], exposed so the plateau
/// [`DARK_TOLERANCE`] was chosen from can be measured again
/// (`tests/dark_background_measurement.rs`).
#[must_use]
pub fn light_body_on_dark(image: &DynamicImage, tolerance: u8) -> Option<(u32, u32, u32, u32)> {
    let gray = image.to_luma8();
    let (rows, columns) = Lattice::both_ways(&gray)?;
    let body = (rows.light_lines(tolerance)?, columns.light_lines(tolerance)?);
    Some(padded_box(&gray, body, 0))
}

/// The box to keep of a page scanned against a dark backing, as `(x, y,
/// width, height)`; [`None`] when the frame holds no document to be sure of.
///
/// Errs towards keeping, because a clipped card is worse than some black left
/// around one:
///
/// 1. the light body is found ([`DARK_TOLERANCE`], [`DARK_LINE_SHARE`]);
/// 2. it is extended outwards over lines measurably above the backing's own level, which is how a
///    dark-printed band along a card's edge is kept ([`DARK_BAND_RISE`]);
/// 3. it is extended to any light mark beyond it that is too large to be dust
///    ([`DARK_MARK_SHARE`]): a logo on a band as black as the backing, which the step before cannot
///    see;
/// 4. a margin of a physical size is added ([`dark_margin_px`]) and clamped to the frame.
///
/// Limit, stated: a band wider than the margin, printed as black as the
/// backing itself and with no light mark on it larger than dust, cannot be
/// told from the backing and is cut to the margin.
#[must_use]
pub fn document_bounds_on_dark(image: &DynamicImage, dpi: Option<u32>) -> Option<(u32, u32, u32, u32)> {
    let gray = image.to_luma8();
    let document = DarkDocument::find(&gray)?;
    Some(padded_box(&gray, document.whole, dark_margin_px(dpi)))
}

/// A lattice box in pixels, grown by `margin` and clamped to the frame.
fn padded_box(gray: &GrayImage, (rows, columns): (Span, Span), margin: u32) -> (u32, u32, u32, u32) {
    let along = |span: Span, size: u32| {
        let pixel = |line: usize| u32::try_from(line).unwrap_or(u32::MAX).saturating_mul(STEP);
        let start = pixel(span.first).saturating_sub(margin);
        let end = pixel(span.last).saturating_add(margin).min(size.saturating_sub(1));
        (start, end.saturating_sub(start).saturating_add(1))
    };
    let (left, width) = along(columns, gray.width());
    let (top, height) = along(rows, gray.height());
    (left, top, width, height)
}

/// Trim a capture to its document against the backing its scanner has.
///
/// On [`Background::Light`] this is [`crop_to_content`] at
/// [`DEFAULT_TOLERANCE`], to the pixel, and `dpi` is not read. On
/// [`Background::Dark`] it is [`document_bounds_on_dark`], and a frame in
/// which no document is sure is returned whole.
#[must_use]
pub fn crop_to_document(image: &DynamicImage, background: Background, dpi: Option<u32>) -> DynamicImage {
    match background {
        Background::Light => crop_to_content(image, DEFAULT_TOLERANCE),
        Background::Measured => crop_to_frame_backing(image, frame_backing(image), dpi),
        Background::Dark => document_bounds_on_dark(image, dpi).map_or_else(
            || image.clone(),
            |(x, y, width, height)| image.crop_imm(x, y, width, height),
        ),
    }
}

/// How much of the most densely printed part of a document on a **dark**
/// backing is print, or [`None`] when it cannot be judged, which a caller must
/// not read as blank.
///
/// A white-backed page is measured against white: anything under 200 is ink.
/// That question has no meaning here. The frame is mostly backing, which is
/// black; the card's own paper reads 174-185 on the measured scanner, so all
/// of it is "ink"; and printed ink is as black as the backing. So this
/// measures the document instead of the frame, and errs towards finding print,
/// because a side that reads empty is offered for deletion:
///
/// 1. [`None`] when no document is sure (an empty frame, a card too dark to see), and when its
///    paper level, the median of its light samples, is under [`DARK_PAPER_MIN`]: that is printed
///    ground, not paper. Also when a light mark lies beyond the light body with no band wide enough
///    to measure: part of the card is too black to be seen, and it is printed.
/// 2. A mark is anything under 200/255 of the paper level (the white-backed rule, scaled to this
///    paper) or a tenth over it (white print on a tinted ground; the measured paper's lightest
///    thousandth is 6% over).
/// 3. The share is that of the densest tile and not of the whole card ([`DARK_TILES`]): a side with
///    only a phone number on it is under 1% print, and is not blank.
/// 4. Measured along the rows and along the columns, and the larger kept: a black stripe from edge
///    to edge has no paper beside it in its own rows, and only the columns cross it.
/// 5. A dark band beyond the light body ([`document_bounds_on_dark`]) is print too.
///
/// At 100 dpi a tile is about seventy samples, so two dark specks side by side
/// on a blank card are enough to read as print. That is the harmless way to be
/// wrong.
///
/// Works on the whole frame or on a page already trimmed. **No blank side
/// from this scanner has been measured**; that a blank back reads near zero is
/// shown only on generated pages.
#[must_use]
pub fn ink_fraction_on_dark(image: &DynamicImage) -> Option<f32> {
    let document = DarkDocument::find(&image.to_luma8())?;
    let paper = document.paper_level();
    if paper < DARK_PAPER_MIN {
        return None;
    }
    let ink_level = paper.saturating_mul(200) / 255;
    let light_level = paper.saturating_mul(11) / 10;
    let (rows, columns) = document.body;
    let band = document.band_share();
    if document.marked_beyond && band <= 0.0 {
        return None;
    }
    Some(
        document
            .rows
            .densest_marked_share(rows, columns, ink_level, light_level)
            .max(
                document
                    .columns
                    .densest_marked_share(columns, rows, ink_level, light_level),
            )
            .max(band),
    )
}

// --- A mid-tone backing ---------------------------------------------------------
//
// Many sheet-fed scanners have a gray backing, and a driver that pads a short
// sheet to the full scan length pads with one flat colour: pure white from an
// Epson ES-500W, a darker gray than the backing from a Brother ADS-2700W. So
// the frame is: gray down both sides of the sheet, something flat below it. Neither the white rules nor
// the black ones find the sheet in that. These measure the gray from the
// frame's side edges and box whatever differs from it.

/// How far a channel may sit from the measured backing and still be backing.
///
/// Measured on an Epson ES-500W at 300 dpi: the backing's own spread is a few
/// levels, and cream or white paper sits 50 or more from it.
const BACKING_TOLERANCE: u8 = 20;

/// How much of the box around what differs from the backing must itself
/// differ for the box to be a sheet. A sheet is solid; the print on a page the
/// same colour as its backing is not, and boxing that would trim a page to its
/// ink with no margin and drop its sparsest lines.
const SHEET_SOLID_PERCENT: usize = 35;

/// The most a channel may vary along a whole row for the row to be padding a
/// driver made up. Nothing a sensor saw is this even: a row of bare backing
/// carries noise and shading, and such a row is no part of the sheet either.
const FLAT_ROW_SPREAD: u8 = 2;

/// The share of a row or column that must differ from the backing for it to
/// count as crossing the sheet. Low, so that a skewed sheet's corners are kept.
const SHEET_SHARE_PERCENT: usize = 5;

/// How far in from the frame's left and right edges the backing is sampled.
const EDGE_STRIP_PX: u32 = 12;

/// Whether `pixel` is within [`BACKING_TOLERANCE`] of `backing`.
fn is_backing(pixel: [u8; 3], backing: [u8; 3]) -> bool {
    pixel
        .iter()
        .zip(backing)
        .all(|(channel, level)| channel.abs_diff(level) <= BACKING_TOLERANCE)
}

/// Whether row `y` is one flat colour from end to end: driver padding.
fn row_is_flat(rgb: &RgbImage, y: u32) -> bool {
    let mut low = [u8::MAX; 3];
    let mut high = [0_u8; 3];
    for x in (0..rgb.width()).step_by(STEP as usize) {
        let pixel = rgb.get_pixel(x, y).0;
        for channel in 0..3 {
            low[channel] = low[channel].min(pixel[channel]);
            high[channel] = high[channel].max(pixel[channel]);
        }
    }
    low.iter().zip(high).all(|(low, high)| high - low <= FLAT_ROW_SPREAD)
}

/// At or below this in every channel, a measured backing is a black one.
///
/// The black backing measured so far reads 0 to 8 (Ambir nScan 690gt) and the
/// gray ones 160 to 190 (Brother ADS-2700W, Epson ES-500W); nothing is known
/// to sit between.
pub const BLACK_BACKING_CEILING: u8 = 48;

/// Whether a measured backing is white, by the measure the light trim uses:
/// within [`DEFAULT_TOLERANCE`] of full white in every channel.
fn is_white_backing(backing: [u8; 3]) -> bool {
    backing
        .iter()
        .all(|channel| *channel >= u8::MAX - DEFAULT_TOLERANCE)
}

/// What a frame's own edges say its scanner's backing is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameBacking {
    /// White or near it, or nothing even enough to measure. The document is
    /// whatever is darker; trimmed as [`Background::Light`].
    Light,
    /// Black or near it ([`BLACK_BACKING_CEILING`]). Trimmed and judged as
    /// [`Background::Dark`].
    Dark,
    /// Any other even colour, such as the gray of most sheet-fed scanners:
    /// the sheet is the solid region that differs from it.
    Tone([u8; 3]),
}

/// Read a frame's backing off its own side edges ([`measure_backing`]) and
/// say which rules it calls for.
///
/// This is what [`Background::Measured`] does, split in two so that a caller
/// can know the answer: a duplex job can then hold both sides of a sheet to
/// one backing, and a page on black can be judged as one afterwards.
///
/// White is [`FrameBacking::Light`] on purpose, even when the edges are
/// evenly white. A white sheet cannot be told from a white backing, and a
/// page that fills the frame has its own paper at the edges; treating that as
/// a backing boxed a page to its largest tinted panel and dropped its header
/// and page number (found in review, 2026-12-22).
#[must_use]
pub fn frame_backing(image: &DynamicImage) -> FrameBacking {
    match measure_backing(image) {
        Some(backing) if backing.iter().all(|channel| *channel <= BLACK_BACKING_CEILING) => FrameBacking::Dark,
        Some(backing) if !is_white_backing(backing) => FrameBacking::Tone(backing),
        _ => FrameBacking::Light,
    }
}

/// Trim a frame to its document against the backing [`frame_backing`] found.
///
/// [`FrameBacking::Tone`] boxes the sheet ([`sheet_bounds_on_backing`]) and,
/// where no sheet stands out, trims as light. `dpi` is only read on a dark
/// backing.
#[must_use]
pub fn crop_to_frame_backing(image: &DynamicImage, backing: FrameBacking, dpi: Option<u32>) -> DynamicImage {
    match backing {
        FrameBacking::Light => crop_to_content(image, DEFAULT_TOLERANCE),
        FrameBacking::Dark => crop_to_document(image, Background::Dark, dpi),
        FrameBacking::Tone(tone) => sheet_bounds_on_backing(image, tone, true).map_or_else(
            || crop_to_content(image, DEFAULT_TOLERANCE),
            |(x, y, width, height)| image.crop_imm(x, y, width, height),
        ),
    }
}

/// The colour of a scanner's backing, whatever it is, measured from the left
/// and right edges of a frame as captured, or [`None`] when the edges are not
/// one even colour (the document reaches them).
///
/// Rows that are one flat colour from end to end are ignored: that is a
/// driver padding a short sheet.
#[must_use]
pub fn measure_backing(image: &DynamicImage) -> Option<[u8; 3]> {
    let rgb = image.to_rgb8();
    let (width, height) = (rgb.width(), rgb.height());
    if width < EDGE_STRIP_PX * 4 || height == 0 {
        return None;
    }
    let mut samples: Vec<[u8; 3]> = Vec::new();
    for y in (0..height).step_by(STEP as usize) {
        if row_is_flat(&rgb, y) {
            continue;
        }
        for offset in (2..EDGE_STRIP_PX).step_by(2) {
            for x in [offset, width - 1 - offset] {
                samples.push(rgb.get_pixel(x, y).0);
            }
        }
    }
    if samples.len() < 64 {
        return None;
    }
    let mut backing = [0_u8; 3];
    for (channel, level) in backing.iter_mut().enumerate() {
        let mut levels: Vec<u8> = samples.iter().map(|pixel| pixel[channel]).collect();
        levels.sort_unstable();
        *level = levels[levels.len() / 2];
    }
    // One even colour, or it is not a backing: at least four fifths of what
    // was sampled has to sit near the median.
    let near = samples.iter().filter(|pixel| is_backing(**pixel, backing)).count();
    (near * 5 >= samples.len() * 4).then_some(backing)
}

/// The first and last index of the flagged runs in `flags`, ignoring runs
/// shorter than `min_run` (dust, a streak from a dirty sensor).
fn span_of_runs(flags: &[bool], min_run: usize) -> Option<(usize, usize)> {
    let mut span: Option<(usize, usize)> = None;
    let mut index = 0;
    while index < flags.len() {
        if !flags[index] {
            index += 1;
            continue;
        }
        let start = index;
        while index < flags.len() && flags[index] {
            index += 1;
        }
        if index - start >= min_run {
            span = Some((span.map_or(start, |(first, _)| first), index - 1));
        }
    }
    span
}

/// Where the sheet lies in a frame whose backing is the even colour
/// `backing`: `(x, y, width, height)` of the box around everything that
/// differs from it, or [`None`] when nothing sheet-sized and solid does.
///
/// A `backing` that is white, or near it, has no sheet that can be told from
/// it this way and always answers [`None`]: see [`frame_backing`].
///
/// The box holds the whole of a skewed sheet, corners included, and no
/// margin is added. Thin lines of difference (dust, a sensor streak) outside
/// the sheet are ignored. With `strip_padding`, rows at the top and bottom of
/// the frame that are one flat colour from end to end are taken for driver
/// padding and left out first; pass `false` for an image that has no such
/// rows, such as one already cropped and then turned.
#[must_use]
pub fn sheet_bounds_on_backing(
    image: &DynamicImage,
    backing: [u8; 3],
    strip_padding: bool,
) -> Option<(u32, u32, u32, u32)> {
    // A sheet cannot be told from a white backing by being "not white": on a
    // page that fills the frame the edges measured are the paper's own, and
    // the solid thing that differs from them is a tinted panel or a picture,
    // with the page's header and footer left outside its box.
    if is_white_backing(backing) {
        return None;
    }
    let rgb = image.to_rgb8();
    let (width, height) = (rgb.width(), rgb.height());
    if width < EDGE_STRIP_PX * 4 || height < STEP {
        return None;
    }
    let step = STEP as usize;
    let xs: Vec<u32> = (0..width).step_by(step).collect();
    let mut ys: Vec<u32> = (0..height).step_by(step).collect();

    if strip_padding {
        let padded = |y: u32| row_is_flat(&rgb, y);
        let first = ys.iter().position(|&y| !padded(y))?;
        let last = ys.iter().rposition(|&y| !padded(y))?;
        ys = ys[first..=last].to_vec();
    }

    let differs = |x: u32, y: u32| !is_backing(rgb.get_pixel(x, y).0, backing);
    let min_run = |pixels: u32| ((pixels / 100).max(16) as usize / step).max(2);

    let row_flags: Vec<bool> = ys
        .iter()
        .map(|&y| xs.iter().filter(|&&x| differs(x, y)).count() * 100 >= xs.len() * SHEET_SHARE_PERCENT)
        .collect();
    let (first_row, last_row) = span_of_runs(&row_flags, min_run(height))?;
    let rows = &ys[first_row..=last_row];

    let column_flags: Vec<bool> = xs
        .iter()
        .map(|&x| rows.iter().filter(|&&y| differs(x, y)).count() * 100 >= rows.len() * SHEET_SHARE_PERCENT)
        .collect();
    let (first_column, last_column) = span_of_runs(&column_flags, min_run(width))?;

    let left = xs[first_column];
    let top = rows[0];
    let right = (xs[last_column] + STEP - 1).min(width - 1);
    let bottom = (rows[rows.len() - 1] + STEP - 1).min(height - 1);
    let (box_width, box_height) = (right - left + 1, bottom - top + 1);
    // Something a twentieth of the frame across is not a sheet.
    if box_width * 20 < width || box_height * 20 < height {
        return None;
    }
    // Nor is something that is mostly backing inside its own box.
    let columns = &xs[first_column..=last_column];
    let differing: usize = rows
        .iter()
        .map(|&y| columns.iter().filter(|&&x| differs(x, y)).count())
        .sum();
    (differing * 100 >= rows.len() * columns.len() * SHEET_SOLID_PERCENT).then_some((left, top, box_width, box_height))
}

/// The most of a line, from either end, that [`clear_backing_residue`] will
/// paint: a twelfth of it, which is the wedge beside a letter sheet three
/// degrees crooked.
const RESIDUE_SHARE: u32 = 12;

/// Paint white the scanner's backing left along the edges of a trimmed page.
///
/// A trim is a box and a sheet is never quite square in it, so wedges of the
/// backing are left inside the box, with the shadow at the sheet's edge.
/// They are not part of the document. Left in, they come out of paper
/// whitening as gray triangles, and a page straightened afterwards turns
/// them with it, so that the sheet looks as crooked as before.
///
/// From each end of every row and column, the unbroken run of samples that
/// are the backing or darker (the shadow) is painted white. The run stops at
/// the first sample of paper. A run longer than a twelfth of the line is not
/// backing (a dark sheet, or print to the edge) and is left alone.
///
/// For a page trimmed against a toned backing ([`FrameBacking::Tone`]);
/// `backing` is that tone.
#[must_use]
pub fn clear_backing_residue(image: &DynamicImage, backing: [u8; 3]) -> DynamicImage {
    use image::GenericImage as _;
    let gray = image.to_luma8();
    let (width, height) = (gray.width(), gray.height());
    // The backing or darker; paper is lighter than both.
    let ceiling = luma_of(backing).saturating_add(BACKING_TOLERANCE);
    let residue = |x: u32, y: u32| gray.get_pixel(x, y).0[0] <= ceiling;
    let run = |length: u32, at: &dyn Fn(u32) -> bool| -> u32 {
        let cap = length / RESIDUE_SHARE;
        let run = (0..length).take_while(|position| at(*position)).take(cap as usize + 1).count() as u32;
        if run > cap { 0 } else { run }
    };
    let mut cleared = image.clone();
    let white = image::Rgba([255, 255, 255, 255]);
    for y in 0..height {
        for x in 0..run(width, &|x| residue(x, y)) {
            cleared.put_pixel(x, y, white);
        }
        for x in 0..run(width, &|x| residue(width - 1 - x, y)) {
            cleared.put_pixel(width - 1 - x, y, white);
        }
    }
    for x in 0..width {
        for y in 0..run(height, &|y| residue(x, y)) {
            cleared.put_pixel(x, y, white);
        }
        for y in 0..run(height, &|y| residue(x, height - 1 - y)) {
            cleared.put_pixel(x, height - 1 - y, white);
        }
    }
    cleared
}

/// The least skew [`estimate_edge_skew`] reports, in degrees: below this a
/// straight edge and the measurement's own noise cannot be told apart.
pub const EDGE_SKEW_MIN_DEGREES: f32 = 0.3;

/// The most skew [`estimate_edge_skew`] reports, in degrees. A card or sheet
/// further round than this is not "askew", and its corners confuse the fit.
pub const EDGE_SKEW_MAX_DEGREES: f32 = 20.0;

/// How far the top edge and the left edge may disagree, in degrees, and still
/// be two edges of one rectangle.
const EDGE_SKEW_AGREEMENT_DEGREES: f64 = 1.5;

/// The middle slope of a run of edge samples, as rise per step along the run;
/// [`None`] when there are too few to say.
///
/// `edge` holds, for each sampled column (or row), where the document starts.
/// The slope is the median over pairs a fixed distance apart, so the short,
/// steep stretch where an edge meets a corner is outvoted by the long edge.
fn median_edge_slope(edge: &[(f64, f64)]) -> Option<f64> {
    const MIN_SAMPLES: usize = 16;
    // The outer sixth at each end is where corners (rounded, or the
    // neighbouring edge) are.
    let trim = edge.len() / 6;
    let middle = edge.get(trim..edge.len().checked_sub(trim)?)?;
    if middle.len() < MIN_SAMPLES {
        return None;
    }
    let span = (middle.len() / 3).max(4);
    let mut slopes: Vec<f64> = middle
        .iter()
        .zip(middle.iter().skip(span))
        .filter_map(|(near, far)| {
            let run = far.0 - near.0;
            (run > 0.0).then(|| (far.1 - near.1) / run)
        })
        .collect();
    if slopes.is_empty() {
        return None;
    }
    slopes.sort_by(f64::total_cmp);
    slopes.get(slopes.len() / 2).copied()
}

/// How far a document is turned, measured from its own edges against the
/// scanner's backing: degrees **clockwise**, or [`None`] when there is no
/// skew worth correcting or no rectangle to measure.
///
/// For what text-line skew ([`estimate_skew`]) cannot measure: a card, a
/// photograph, a blank sheet. `backing` is the backing's colour
/// ([`measure_backing`]); the image is a frame, or a frame already cropped to
/// the box around the document, with backing still showing in its corners.
///
/// The top edge and the left edge are each traced where the image first
/// differs from the backing, and a line is fitted to the middle of each. They
/// must agree ([`None`] otherwise: the thing is not a rectangle, or its edge
/// cannot be told from the backing), and the answer is their mean. Angles
/// under [`EDGE_SKEW_MIN_DEGREES`] and over [`EDGE_SKEW_MAX_DEGREES`] are not
/// reported.
///
/// To straighten, turn the other way: `rotate_degrees_colored(image, -angle,
/// backing)`.
#[must_use]
pub fn estimate_edge_skew(image: &DynamicImage, backing: [u8; 3]) -> Option<f32> {
    /// Consecutive samples that must differ from the backing before an edge
    /// is believed: a speck is one sample, an edge goes on.
    const RUN: u32 = 3;
    let rgb = image.to_rgb8();
    let (width, height) = (rgb.width(), rgb.height());
    if width < 64 || height < 64 {
        return None;
    }
    let differs = |x: u32, y: u32| !is_backing(rgb.get_pixel(x, y).0, backing);
    // Where the document starts, looking along one line of samples.
    let first_run = |along: u32, limit: u32, at: &dyn Fn(u32) -> bool| -> Option<u32> {
        let mut run = 0_u32;
        for position in 0..limit {
            if at(position) {
                run += 1;
                if run == RUN {
                    return Some(position + 1 - RUN);
                }
            } else {
                run = 0;
            }
        }
        let _ = along;
        None
    };

    let step = STEP as usize;
    let top: Vec<(f64, f64)> = (0..width)
        .step_by(step)
        .filter_map(|x| first_run(x, height, &|y| differs(x, y)).map(|y| (f64::from(x), f64::from(y))))
        .collect();
    let left: Vec<(f64, f64)> = (0..height)
        .step_by(step)
        .filter_map(|y| first_run(y, width, &|x| differs(x, y)).map(|x| (f64::from(y), f64::from(x))))
        .collect();

    // Turned clockwise, the top edge falls to the right and the left edge
    // runs back to the left on its way down.
    let from_top = median_edge_slope(&top)?.atan().to_degrees();
    let from_left = (-median_edge_slope(&left)?).atan().to_degrees();
    if (from_top - from_left).abs() > EDGE_SKEW_AGREEMENT_DEGREES {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    let angle = ((from_top + from_left) / 2.0) as f32;
    (EDGE_SKEW_MIN_DEGREES..=EDGE_SKEW_MAX_DEGREES)
        .contains(&angle.abs())
        .then_some(angle)
}

/// Turn an image clockwise by any angle, in degrees.
///
/// The nearest quarter turn is applied losslessly ([`rotate`]); what is left
/// over, at most 45 degrees either way, is resampled onto a canvas grown to
/// hold the whole turned image, its new corners filled with `fill` — the
/// scanner's backing. So `90.0` is exact and `1.5` straightens a skewed page
/// without clipping it. Negative angles turn anticlockwise.
///
/// To undo a measured skew, pass `-estimate.angle_degrees` from
/// [`estimate_skew`], whose angle is anticlockwise.
#[must_use]
pub fn rotate_degrees(image: &DynamicImage, degrees_clockwise: f32, fill: Background) -> DynamicImage {
    let level = fill.level();
    rotate_degrees_colored(image, degrees_clockwise, [level, level, level])
}

/// [`rotate_degrees`] with the new corners filled with one opaque colour, such
/// as a backing measured by [`measure_backing`].
#[must_use]
pub fn rotate_degrees_colored(image: &DynamicImage, degrees_clockwise: f32, fill: [u8; 3]) -> DynamicImage {
    if !degrees_clockwise.is_finite() {
        return image.clone();
    }
    let degrees = degrees_clockwise.rem_euclid(360.0);
    let quarters = (degrees / 90.0).round();
    let residual = degrees - quarters * 90.0;
    let orientation = if quarters == 1.0 {
        Orientation::Clockwise90
    } else if quarters == 2.0 {
        Orientation::UpsideDown
    } else if quarters == 3.0 {
        Orientation::Anticlockwise90
    } else {
        Orientation::Upright
    };
    let turned = rotate(image, orientation);
    if residual.abs() < QUARTER_TURN_SLACK_DEGREES {
        turned
    } else {
        // `apply_deskew_filled` counts anticlockwise.
        apply_deskew_colored(&turned, -residual, fill)
    }
}

/// How far from a quarter turn an angle may be and still be treated as one.
const QUARTER_TURN_SLACK_DEGREES: f32 = 0.005;

/// What [`tidy_page`] does to a page. The default crops to the document,
/// measuring the backing from the frame, and changes nothing else.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tidy {
    /// The scanner's backing; see [`crate::backend::backing_of`].
    pub background: Background,
    /// Trim to the document ([`crop_to_document`]).
    pub crop: bool,
    /// Measure the page's skew from its text lines and straighten it when the
    /// measurement is trustworthy ([`estimate_skew`]). Not done on a dark
    /// backing: the measurement was tuned on light pages.
    pub deskew: bool,
    /// A turn to apply, clockwise, in degrees ([`rotate_degrees`]).
    pub rotate_degrees: f32,
}

impl Default for Tidy {
    fn default() -> Self {
        Self {
            background: Background::Measured,
            crop: true,
            deskew: false,
            rotate_degrees: 0.0,
        }
    }
}

/// Crop, straighten and turn one encoded page, returning PNG bytes.
///
/// In that order: crop, then the automatic deskew, then the requested turn,
/// then — when anything was turned by other than a quarter — one more crop to
/// take off the corners the turn added. `dpi` is the page's delivered
/// resolution, which the dark-backing crop uses to size its margin.
///
/// # Errors
/// [`ImageOpError::Decode`] when `bytes` is not a supported image, and
/// [`ImageOpError::Encode`] when the result cannot be written.
pub fn tidy_page(bytes: &[u8], dpi: Option<u32>, options: &Tidy) -> Result<Vec<u8>, ImageOpError> {
    let mut image = decode(bytes)?;
    // Measured on the frame as captured, while its edges are still backing.
    let backing = match options.background {
        Background::Measured => frame_backing(&image),
        Background::Light => FrameBacking::Light,
        Background::Dark => FrameBacking::Dark,
    };
    let fill = match backing {
        FrameBacking::Light => [u8::MAX; 3],
        FrameBacking::Dark => [0; 3],
        FrameBacking::Tone(tone) => tone,
    };
    if options.crop {
        image = crop_to_frame_backing(&image, backing, dpi);
    }
    let mut resampled = false;
    if options.deskew && backing != FrameBacking::Dark {
        let estimate = estimate_skew(&image);
        if estimate.should_correct() {
            image = apply_deskew_colored(&image, estimate.angle_degrees, fill);
            resampled = true;
        }
    }
    if options.rotate_degrees.is_finite() && options.rotate_degrees != 0.0 {
        let past_quarter = options.rotate_degrees.rem_euclid(90.0);
        resampled |= past_quarter.min(90.0 - past_quarter) >= QUARTER_TURN_SLACK_DEGREES;
        image = rotate_degrees_colored(&image, options.rotate_degrees, fill);
    }
    if resampled && options.crop {
        image = match backing {
            // The corners the turn added are the measured colour, so the same
            // colour finds the sheet again. The frame's edges are no longer
            // backing, so it is not measured a second time.
            FrameBacking::Tone(tone) => sheet_bounds_on_backing(&image, tone, false).map_or_else(
                || image.clone(),
                |(x, y, width, height)| image.crop_imm(x, y, width, height),
            ),
            other => crop_to_frame_backing(&image, other, dpi),
        };
    }
    encode_png(&image)
}

#[cfg(test)]
mod tests {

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

    #[test]
    fn quarter_turns_compose_and_wrap() {
        // The rules the page model relies on: 90 + 90 = 180, 270 + 90 = 0,
        // and a left turn undoes a right turn from every starting point.
        assert_eq!(Orientation::Clockwise90.turned_right(), Orientation::UpsideDown);
        assert_eq!(Orientation::Anticlockwise90.turned_right(), Orientation::Upright);
        for start in [
            Orientation::Upright,
            Orientation::Clockwise90,
            Orientation::UpsideDown,
            Orientation::Anticlockwise90,
        ] {
            assert_eq!(start.turned_right().turned_left(), start, "{start:?}");
            assert_eq!(
                start.turned_right().degrees_clockwise(),
                (start.degrees_clockwise() + 90) % 360
            );
        }
        assert!(Orientation::Clockwise90.swaps_axes());
        assert!(!Orientation::UpsideDown.swaps_axes());
    }

    /// Every orientation with the turn that undoes it.
    const ALL_WITH_INVERSE: [(Orientation, Orientation); 4] = [
        (Orientation::Upright, Orientation::Upright),
        (Orientation::Clockwise90, Orientation::Anticlockwise90),
        (Orientation::UpsideDown, Orientation::UpsideDown),
        (Orientation::Anticlockwise90, Orientation::Clockwise90),
    ];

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

    /// Where one pixel went: `((source x, source y), (turned x, turned y))`.
    type Landing = ((u32, u32), (u32, u32));

    /// Assert every source pixel of the 2 x 3 page landed where `expected`
    /// says.
    fn assert_pixels_landed(turned: &DynamicImage, expected: &[Landing]) {
        assert_eq!(expected.len(), 6, "the table must cover every pixel");
        for ((x, y), (tx, ty)) in expected {
            assert_eq!(
                turned.get_pixel(*tx, *ty),
                cell_color(*x, *y),
                "source ({x},{y}) should land at ({tx},{ty})"
            );
        }
    }

    #[test]
    fn upright_is_the_page_unchanged() {
        let page = six_pixel_page();
        let same = rotate(&page, Orientation::Upright);
        assert_eq!((same.width(), same.height()), (2, 3));
        assert_eq!(same.as_bytes(), page.as_bytes());
    }

    #[test]
    fn a_clockwise_quarter_turn_puts_the_top_left_pixel_top_right() {
        // Visually clockwise: the top edge becomes the right edge, so the
        // top-left corner lands top-right and the bottom-left lands top-left.
        // Source (x, y) -> (H - 1 - y, x) with H = 3.
        let turned = rotate(&six_pixel_page(), Orientation::Clockwise90);
        assert_eq!((turned.width(), turned.height()), (3, 2));
        assert_pixels_landed(
            &turned,
            &[
                ((0, 0), (2, 0)),
                ((1, 0), (2, 1)),
                ((0, 1), (1, 0)),
                ((1, 1), (1, 1)),
                ((0, 2), (0, 0)),
                ((1, 2), (0, 1)),
            ],
        );
    }

    #[test]
    fn a_half_turn_swaps_opposite_corners() {
        // Source (x, y) -> (W - 1 - x, H - 1 - y); the shape is unchanged.
        let turned = rotate(&six_pixel_page(), Orientation::UpsideDown);
        assert_eq!((turned.width(), turned.height()), (2, 3));
        assert_pixels_landed(
            &turned,
            &[
                ((0, 0), (1, 2)),
                ((1, 0), (0, 2)),
                ((0, 1), (1, 1)),
                ((1, 1), (0, 1)),
                ((0, 2), (1, 0)),
                ((1, 2), (0, 0)),
            ],
        );
    }

    #[test]
    fn an_anticlockwise_quarter_turn_puts_the_top_right_pixel_top_left() {
        // Source (x, y) -> (y, W - 1 - x) with W = 2.
        let turned = rotate(&six_pixel_page(), Orientation::Anticlockwise90);
        assert_eq!((turned.width(), turned.height()), (3, 2));
        assert_pixels_landed(
            &turned,
            &[
                ((0, 0), (0, 1)),
                ((1, 0), (0, 0)),
                ((0, 1), (1, 1)),
                ((1, 1), (1, 0)),
                ((0, 2), (2, 1)),
                ((1, 2), (2, 0)),
            ],
        );
    }

    #[test]
    fn the_inverse_turn_restores_the_original() {
        let page = six_pixel_page();
        for (turn, inverse) in ALL_WITH_INVERSE {
            let restored = rotate(&rotate(&page, turn), inverse);
            assert_eq!(
                (restored.width(), restored.height()),
                (2, 3),
                "{turn:?} then {inverse:?}"
            );
            assert_eq!(restored.as_bytes(), page.as_bytes(), "{turn:?} then {inverse:?}");
        }
    }

    #[test]
    fn turning_keeps_the_capture_color_type() {
        // The reason `rotate` uses the `DynamicImage` methods: a gray document
        // page must not come back as RGBA at four times the size.
        let gray = DynamicImage::ImageLuma8(GrayImage::from_pixel(4, 6, Luma([90])));
        for (turn, _) in ALL_WITH_INVERSE {
            let turned = rotate(&gray, turn);
            assert_eq!(turned.color(), gray.color(), "{turn:?}");
            assert_eq!(turned.as_bytes().len(), gray.as_bytes().len(), "{turn:?}");
        }
    }

    /// A form-like page with repeated baselines and varied text runs. Unlike a
    /// solid rectangle, this has the row projection real office pages
    /// use for deskew.
    fn synthetic_form() -> DynamicImage {
        let mut page = GrayImage::from_pixel(520, 760, Luma([255]));
        for (line, y) in (80..680).step_by(34).enumerate() {
            let right = 170 + (line as u32 * 73) % 290;
            for py in y..y + 5 {
                for x in 45..right {
                    page.put_pixel(x, py, Luma([25]));
                }
            }
        }
        // A vertical form rule keeps this closer to a mixed page and
        // proves horizontal lines, not just any edge, determine the result.
        for y in 55..710 {
            page.put_pixel(35, y, Luma([90]));
        }
        DynamicImage::ImageLuma8(page)
    }

    #[test]
    fn projection_profile_recovers_a_three_degree_document_skew() {
        let crooked = apply_deskew(&synthetic_form(), 3.2);
        let estimate = estimate_skew(&crooked);
        assert!(
            (estimate.angle_degrees + 3.2).abs() <= 0.15,
            "expected about -3.2 degrees, got {estimate:?}"
        );
        assert!(estimate.confidence >= DESKEW_CONFIDENCE_RATIO, "{estimate:?}");
    }

    #[test]
    fn a_skew_between_five_and_eight_degrees_is_found_and_offered() {
        // Corpus study D3: the sweep stopped at five degrees, so a 6.5 degree
        // misfeed pinned at its edge and was never offered.
        for skew in [6.5_f32, -7.2] {
            let estimate = estimate_skew(&apply_deskew(&synthetic_form(), skew));
            assert!(
                (estimate.angle_degrees + skew).abs() <= 0.15,
                "expected about {:+.1} degrees, got {estimate:?}",
                -skew
            );
            assert!(estimate.should_correct(), "{estimate:?}");
        }
        // Past the sweep the edge is still marked unconfident, not offered.
        let beyond = estimate_skew(&apply_deskew(&synthetic_form(), 11.0));
        assert!(!beyond.should_correct(), "{beyond:?}");
    }

    #[test]
    fn confident_document_deskew_makes_the_lines_level_and_keeps_grayscale() {
        let crooked = apply_deskew(&synthetic_form(), -2.6);
        let before = estimate_skew(&crooked);
        let (straight, applied) = deskew_document(&crooked);
        let after = estimate_skew(&straight);

        assert_eq!(applied, before);
        assert!(applied.should_correct(), "{applied:?}");
        assert!(after.angle_degrees.abs() <= 0.15, "after correction: {after:?}");
        assert_eq!(
            straight.color(),
            image::ColorType::L8,
            "grayscale must not inflate to RGBA"
        );
    }

    #[test]
    fn blank_and_sub_degree_pages_are_pixel_for_pixel_no_ops() {
        let blank = DynamicImage::ImageLuma8(GrayImage::from_pixel(420, 640, Luma([255])));
        let (same_blank, blank_estimate) = deskew_document(&blank);
        assert!(!blank_estimate.should_correct());
        assert_eq!(same_blank.as_bytes(), blank.as_bytes());

        let almost_level = apply_deskew(&synthetic_form(), 0.55);
        let (same_page, estimate) = deskew_document(&almost_level);
        assert!(estimate.angle_degrees.abs() < DESKEW_MIN_ANGLE_DEGREES, "{estimate:?}");
        assert_eq!(same_page.as_bytes(), almost_level.as_bytes());
        assert_eq!(
            (same_page.width(), same_page.height()),
            (almost_level.width(), almost_level.height())
        );
    }

    #[test]
    fn correction_expands_the_canvas_instead_of_clipping_page_corners() {
        let crooked = apply_deskew(&synthetic_form(), 2.5);
        let (straight, estimate) = deskew_document(&crooked);
        assert!(estimate.should_correct(), "{estimate:?}");
        assert!(straight.width() > crooked.width());
        assert!(straight.height() > crooked.height());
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
    fn finds_content_anchored_at_the_top_like_a_real_card_capture() {
        // Mirrors the measured geometry: the card lands at the scan origin and
        // the remaining ~85% of the sheet is blank.
        let page = page_with_block(600, 1200, 0, 0, 400, 160);
        let bounds = content_bounds(&page, DEFAULT_TOLERANCE);
        let Some((x, y, w, h)) = bounds else {
            panic!("expected to find the block");
        };
        assert_eq!((x, y), (0, 0), "content starts at the origin");
        // Width and height include the margin but stay inside the page.
        assert!(w >= 400 && w <= 400 + MARGIN_PX + 1, "width was {w}");
        assert!(h >= 160 && h <= 160 + MARGIN_PX + 1, "height was {h}");
        assert!(h < 1200, "the blank tail must be trimmed");
    }

    #[test]
    fn a_blank_page_reports_no_content() {
        let blank = DynamicImage::ImageRgb8(RgbImage::from_pixel(200, 200, Rgb([255, 255, 255])));
        assert_eq!(content_bounds(&blank, DEFAULT_TOLERANCE), None);
    }

    #[test]
    fn cropping_a_blank_page_leaves_it_whole_rather_than_empty() {
        let blank = DynamicImage::ImageRgb8(RgbImage::from_pixel(200, 300, Rgb([255, 255, 255])));
        let cropped = crop_to_content(&blank, DEFAULT_TOLERANCE);
        assert_eq!((cropped.width(), cropped.height()), (200, 300));
    }

    #[test]
    fn cropping_shrinks_a_mostly_blank_capture() {
        let page = page_with_block(800, 2000, 40, 40, 300, 200);
        let cropped = crop_to_content(&page, DEFAULT_TOLERANCE);
        assert!(cropped.height() < 400, "height was {}", cropped.height());
        assert!(cropped.width() < 500, "width was {}", cropped.width());
        assert!(cropped.width() >= 300 && cropped.height() >= 200);
    }

    #[test]
    fn near_white_paper_texture_is_not_mistaken_for_content() {
        // Scanner white sits in the high 240s; the tolerance must absorb it.
        let page = DynamicImage::ImageRgb8(RgbImage::from_pixel(120, 120, Rgb([246, 246, 246])));
        assert_eq!(content_bounds(&page, DEFAULT_TOLERANCE), None);
    }

    #[test]
    fn png_round_trips_through_encode_and_decode() {
        let page = page_with_block(40, 40, 5, 5, 10, 10);
        let Ok(bytes) = encode_png(&page) else {
            panic!("encoding a synthetic page must succeed");
        };
        assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G']));
        let Ok(decoded) = decode(&bytes) else {
            panic!("decoding our own PNG must succeed");
        };
        assert_eq!((decoded.width(), decoded.height()), (40, 40));
    }

    #[test]
    fn decoding_rubbish_is_an_error_not_a_panic() {
        assert!(matches!(
            decode(b"not an image at all"),
            Err(ImageOpError::Decode { .. })
        ));
    }

}

#[cfg(test)]
mod dark_backing_tests {
    use image::{
        Rgb,
        RgbImage,
    };

    use super::*;

    /// What the card shows on the side being scanned.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Side {
        /// Bars of print over about a fifth of the card.
        Printed,
        /// Paper and nothing else.
        Blank,
        /// No card in the frame at all.
        Missing,
    }

    /// One capture from a black-backed card scanner.
    #[derive(Clone, Copy)]
    struct Scene {
        dpi: u32,
        /// Inches from the frame's left edge to the card's (before any skew).
        left: f64,
        /// Inches from the frame's top edge to the card's; negative feeds the
        /// card off the top of the frame.
        top: f64,
        /// Clockwise turn of the card about its own centre.
        skew_degrees: f64,
        side: Side,
        colour: bool,
    }

    const FRAME_INCHES: (f64, f64) = (4.32, 3.5);
    const CARD_INCHES: (f64, f64) = (3.5, 2.0);
    /// The clear laminate reaches this far past the card on every side.
    const LAMINATE_INCHES: f64 = 0.2;

    impl Scene {
        const fn new(dpi: u32, side: Side) -> Self {
            Self {
                dpi,
                left: 0.4,
                top: 0.3,
                skew_degrees: 0.0,
                side,
                colour: false,
            }
        }

        fn px(self, inches: f64) -> f64 {
            inches * f64::from(self.dpi)
        }

        #[expect(
            clippy::as_conversions,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a fixture's frame size, a few thousand pixels at most"
        )]
        fn frame_px(self) -> (u32, u32) {
            (
                self.px(FRAME_INCHES.0).round() as u32,
                self.px(FRAME_INCHES.1).round() as u32,
            )
        }

        /// The card's centre and half extents, in pixels.
        fn card(self) -> (f64, f64, f64, f64) {
            let half_width = self.px(CARD_INCHES.0) / 2.0;
            let half_height = self.px(CARD_INCHES.1) / 2.0;
            (
                self.px(self.left) + half_width,
                self.px(self.top) + half_height,
                half_width,
                half_height,
            )
        }

        /// The card's bounding box in the frame, skew included, clamped to
        /// the frame: `(left, top, right, bottom)` in pixels.
        fn card_box(self) -> (f64, f64, f64, f64) {
            let (centre_x, centre_y, half_width, half_height) = self.card();
            let (sin, cos) = self.skew_degrees.to_radians().sin_cos();
            let reach_x = half_width.mul_add(cos.abs(), half_height * sin.abs());
            let reach_y = half_width.mul_add(sin.abs(), half_height * cos.abs());
            let (width, height) = self.frame_px();
            (
                (centre_x - reach_x).max(0.0),
                (centre_y - reach_y).max(0.0),
                (centre_x + reach_x).min(f64::from(width) - 1.0),
                (centre_y + reach_y).min(f64::from(height) - 1.0),
            )
        }

        /// The level at one pixel: backing with specks, then laminate haze
        /// with a glint along its edge, then paper, then print.
        fn level(self, x: u32, y: u32) -> u8 {
            // A cheap deterministic hash, so every run draws the same dust.
            let hash = x
                .wrapping_mul(73_856_093)
                .wrapping_add(y.wrapping_mul(19_349_663))
                .wrapping_mul(2_654_435_761)
                .rotate_left(13);
            let noise = |span: u32| u8::try_from((hash >> 7).checked_rem(span).unwrap_or(0)).unwrap_or(0);
            let backing = if hash.checked_rem(211) == Some(0) {
                // A speck: the measured border's maximum was 147.
                80_u8.saturating_add(noise(68))
            } else {
                noise(9)
            };
            if self.side == Side::Missing {
                return backing;
            }
            let (centre_x, centre_y, half_width, half_height) = self.card();
            let (sin, cos) = self.skew_degrees.to_radians().sin_cos();
            let dx = f64::from(x) - centre_x;
            let dy = f64::from(y) - centre_y;
            // Card-local coordinates: the frame's pixel turned back by the skew.
            let u = cos.mul_add(dx, sin * dy);
            let v = (-sin).mul_add(dx, cos * dy);
            let reach = self.px(LAMINATE_INCHES);
            let outside = (u.abs() - half_width).max(v.abs() - half_height);
            if outside > reach {
                return backing;
            }
            if outside > 0.0 {
                // The laminate's edge catches the light; the rest is a haze
                // barely off black.
                let glint = outside > reach - self.px(0.02);
                return if glint {
                    45_u8.saturating_add(noise(16))
                } else {
                    7_u8.saturating_add(noise(11))
                };
            }
            let paper = 172_u8.saturating_add(noise(9));
            if self.side == Side::Blank {
                return paper;
            }
            // Print: bars 0.04 in thick every 0.1 in, over the middle 70% of
            // the card's height and 80% of its width: 0.7 * 0.4 * 0.8 = 22.4%.
            let across = (u + half_width) / (2.0 * half_width);
            let down = (v + half_height) / (2.0 * half_height);
            let in_text_block = (0.1..0.9).contains(&across) && (0.15..0.85).contains(&down);
            let in_bar = ((v + half_height) / self.px(0.1)).fract() < 0.4;
            if in_text_block && in_bar { 20 } else { paper }
        }

        fn image(self) -> DynamicImage {
            let (width, height) = self.frame_px();
            if self.colour {
                DynamicImage::ImageRgb8(RgbImage::from_fn(width, height, |x, y| {
                    let level = self.level(x, y);
                    Rgb([level, level, level])
                }))
            } else {
                DynamicImage::ImageLuma8(GrayImage::from_fn(width, height, |x, y| Luma([self.level(x, y)])))
            }
        }
    }

    /// Near-black noise for the fixtures drawn by hand: 0 to 8, as measured.
    fn backing_level(x: u32, y: u32) -> u8 {
        u8::try_from((x.wrapping_mul(7).wrapping_add(y.wrapping_mul(13))) % 9).unwrap_or(0)
    }

    /// A gray frame on the black backing, `level` drawing the document.
    fn drawn(width: u32, height: u32, level: impl Fn(u32, u32) -> Option<u8>) -> DynamicImage {
        DynamicImage::ImageLuma8(GrayImage::from_fn(width, height, |x, y| {
            Luma([level(x, y).unwrap_or_else(|| backing_level(x, y))])
        }))
    }

    /// The box holds the whole card and no more than the margin (plus `slack`
    /// pixels for the sampling lattice and a skewed corner's tip) around it.
    fn assert_boxes_the_card(scene: Scene, slack: f64, what: &str) {
        let image = scene.image();
        let Some((x, y, width, height)) = document_bounds_on_dark(&image, Some(scene.dpi)) else {
            panic!("{what}: no card found");
        };
        let (left, top, right, bottom) = scene.card_box();
        let (frame_width, frame_height) = scene.frame_px();
        let margin = f64::from(dark_margin_px(Some(scene.dpi)));
        let box_right = f64::from(x) + f64::from(width) - 1.0;
        let box_bottom = f64::from(y) + f64::from(height) - 1.0;
        let found = format!(
            "{what}: box ({x}, {y}, {width}, {height}) around card ({left:.0}, {top:.0})-({right:.0}, {bottom:.0})"
        );
        // Nothing of the card is cut off...
        assert!(f64::from(x) <= left && f64::from(y) <= top, "{found}");
        assert!(box_right >= right.min(f64::from(frame_width) - 1.0), "{found}");
        assert!(box_bottom >= bottom.min(f64::from(frame_height) - 1.0), "{found}");
        // ...and the black around it is gone.
        assert!(f64::from(x) >= (left - margin - slack).max(0.0), "{found}");
        assert!(f64::from(y) >= (top - margin - slack).max(0.0), "{found}");
        assert!(box_right <= right + margin + slack, "{found}");
        assert!(box_bottom <= bottom + margin + slack, "{found}");
    }

    #[test]
    fn a_card_flush_to_the_top_and_one_side_is_trimmed_to_itself() {
        // How the front of a bare card arrives: the scan starts at its leading
        // edge, and it was fed against a guide. Two sides of the frame are
        // paper, which no reading of the frame's border could call black.
        for left in [-0.05, FRAME_INCHES.0 - CARD_INCHES.0 + 0.05] {
            for dpi in [100, 600] {
                let scene = Scene {
                    left,
                    top: -0.1,
                    ..Scene::new(dpi, Side::Blank)
                };
                let image = scene.image();
                assert_boxes_the_card(scene, 12.0, &format!("{dpi} dpi, flush at {left}"));
                let (x, y, width, height) = document_bounds_on_dark(&image, Some(dpi)).unwrap();
                assert_eq!(y, 0, "the box starts at the frame's edge");
                assert!(height < image.height() && width < image.width(), "the black is trimmed");
                assert_eq!(left < 0.0, x == 0);
                let blank = ink_fraction_on_dark(&image).expect("a card is there");
                assert!(blank < 0.005, "read {blank}");
            }
        }
    }

    #[test]
    fn the_card_is_boxed_on_black_at_both_sizes_in_gray_and_colour() {
        for dpi in [100, 600] {
            for colour in [false, true] {
                for side in [Side::Printed, Side::Blank] {
                    let scene = Scene {
                        colour,
                        ..Scene::new(dpi, side)
                    };
                    assert_boxes_the_card(scene, 4.0, &format!("{dpi} dpi, colour {colour}"));
                    let cropped = crop_to_document(&scene.image(), Background::Dark, Some(dpi));
                    let inches = |pixels: u32| f64::from(pixels) / f64::from(dpi);
                    assert!(
                        (inches(cropped.width()) - CARD_INCHES.0 - 0.6).abs() < 0.06
                            && (inches(cropped.height()) - CARD_INCHES.1 - 0.6).abs() < 0.06,
                        "{dpi} dpi: cropped to {:.2} x {:.2} in",
                        inches(cropped.width()),
                        inches(cropped.height())
                    );
                    assert_eq!(
                        cropped.color(),
                        scene.image().color(),
                        "the capture's channels are kept"
                    );
                }
            }
        }
    }

    #[test]
    fn the_white_backed_rule_keeps_a_black_frame_whole() {
        // What the app did before 2026-12-14, and why it had to change: with
        // white as the reference the whole frame is content.
        let image = Scene::new(100, Side::Printed).image();
        let (width, height) = (image.width(), image.height());
        let (_, _, box_width, box_height) = content_bounds(&image, DEFAULT_TOLERANCE).unwrap();
        assert!(box_width >= width - STEP && box_height >= height - STEP);
    }

    #[test]
    fn a_skewed_card_keeps_its_corners() {
        for (dpi, slack) in [(100, 6.0), (600, 12.0)] {
            for skew_degrees in [2.0, -2.0] {
                let scene = Scene {
                    skew_degrees,
                    top: 0.5,
                    ..Scene::new(dpi, Side::Printed)
                };
                assert_boxes_the_card(scene, slack, &format!("{dpi} dpi skewed {skew_degrees}"));
            }
        }
    }

    #[test]
    fn dust_on_the_backing_does_not_stretch_the_box() {
        // The fixture's backing carries a speck over the tolerance about every
        // two hundredth pixel, right to the frame's corners. One sample being
        // enough (the white-backed rule) boxes the whole frame.
        let scene = Scene::new(600, Side::Blank);
        let image = scene.image();
        let gray = image.to_luma8();
        let specks = gray
            .enumerate_pixels()
            .filter(|(x, y, level)| *x < 100 && *y < 100 && level.0[0] > DARK_TOLERANCE)
            .count();
        assert!(specks > 10, "the fixture has dust in its corner: {specks}");
        assert_boxes_the_card(scene, 4.0, "dusty backing");
    }

    #[test]
    fn at_the_white_tolerance_the_laminate_is_boxed_instead_of_the_card() {
        // Why a dark backing has its own tolerance: at 24 the laminate's edge
        // glints count, and the box is the laminate. On real pages the glints
        // come and go with the mode, so the box did too.
        let scene = Scene::new(100, Side::Blank);
        let image = scene.image();
        let (_, _, card_width, _) = light_body_on_dark(&image, DARK_TOLERANCE).unwrap();
        let (_, _, loose_width, _) = light_body_on_dark(&image, DEFAULT_TOLERANCE).unwrap();
        assert!(
            loose_width > card_width + 12,
            "card box {card_width} px wide, at the white tolerance {loose_width}"
        );
    }

    #[test]
    fn an_empty_black_frame_holds_no_document_and_is_left_whole() {
        for dpi in [100, 600] {
            let image = Scene::new(dpi, Side::Missing).image();
            assert_eq!(document_bounds_on_dark(&image, Some(dpi)), None, "{dpi} dpi");
            let cropped = crop_to_document(&image, Background::Dark, Some(dpi));
            assert_eq!((cropped.width(), cropped.height()), (image.width(), image.height()));
            assert_eq!(ink_fraction_on_dark(&image), None, "{dpi} dpi: nothing to judge");
        }
    }

    #[test]
    fn a_blank_side_a_printed_side_and_an_empty_frame_read_differently() {
        // 0.02 is the app's blank threshold (`BLANK_INK_FRACTION`), measured
        // on white-backed pages and kept.
        for dpi in [100, 600] {
            for colour in [false, true] {
                for skew_degrees in [0.0, 2.0] {
                    let scene = |side| Scene {
                        colour,
                        skew_degrees,
                        top: 0.5,
                        ..Scene::new(dpi, side)
                    };
                    let what = format!("{dpi} dpi, colour {colour}, skew {skew_degrees}");
                    let blank = ink_fraction_on_dark(&scene(Side::Blank).image()).expect("a card is there");
                    let printed = ink_fraction_on_dark(&scene(Side::Printed).image()).expect("a card is there");
                    assert!(blank < 0.005, "{what}: a blank side read {blank}");
                    // The bars are 40% of the text block; a tile holds two or
                    // three of them, so it can read well over that.
                    assert!((0.35..0.75).contains(&printed), "{what}: a printed side read {printed}");
                    assert_eq!(ink_fraction_on_dark(&scene(Side::Missing).image()), None, "{what}");
                }
            }
        }
    }

    #[test]
    fn ink_is_the_same_on_the_frame_and_on_the_trimmed_page() {
        // The app measures after trimming; the answer must not depend on it.
        for side in [Side::Blank, Side::Printed] {
            let scene = Scene {
                skew_degrees: 2.0,
                top: 0.5,
                ..Scene::new(100, side)
            };
            let image = scene.image();
            let trimmed = crop_to_document(&image, Background::Dark, Some(100));
            assert!(trimmed.height() < image.height());
            let on_frame = ink_fraction_on_dark(&image).unwrap();
            let on_page = ink_fraction_on_dark(&trimmed).unwrap();
            assert!(
                (on_frame - on_page).abs() < 0.01,
                "{on_frame} on the frame, {on_page} trimmed"
            );
        }
    }

    /// A 3.5 x 2 in card at 100 dpi: `ground` with bars of `print` over 21.6%.
    fn barred_card(ground: u8, print: u8) -> DynamicImage {
        drawn(432, 350, |x, y| {
            let on_card = (40..390).contains(&x) && (100..300).contains(&y);
            let on_print = (80..350).contains(&x) && (130..270).contains(&y) && y % 10 < 4;
            on_card.then_some(if on_print { print } else { ground })
        })
    }

    #[test]
    fn white_text_on_a_tinted_ground_is_print() {
        // nothing on such a side is darker than its paper,
        // so it read 0% and was offered for deletion as blank.
        let printed = ink_fraction_on_dark(&barred_card(155, 184)).expect("light enough to judge");
        assert!(
            (0.35..0.75).contains(&printed),
            "white print on a tinted ground read {printed}"
        );
        let blank = ink_fraction_on_dark(&barred_card(155, 155)).expect("light enough to judge");
        assert!(blank < 0.005, "bare paper read {blank}");
    }

    #[test]
    fn a_side_far_darker_than_the_scanners_white_is_never_judged_blank() {
        // Solid brand color, with or without white print: printed ground is
        // not paper, so there is no blank side to find.
        for ground in [70, 100, 140] {
            assert_eq!(
                ink_fraction_on_dark(&barred_card(ground, 184)),
                None,
                "printed on {ground}"
            );
            assert_eq!(
                ink_fraction_on_dark(&barred_card(ground, ground)),
                None,
                "plain {ground}"
            );
        }
        // White print on a ground as dark as the backing is the only light
        // there is: sparse, it makes no document; dense, it is full of print.
        let dense = ink_fraction_on_dark(&barred_card(30, 184));
        assert!(dense.is_none_or(|ink| ink > 0.2), "white on near-black read {dense:?}");
    }

    #[test]
    fn a_black_stripe_across_a_white_side_is_print() {
        // The back of a card with a magnetic stripe and nothing else. The
        // stripe's own rows hold no paper, so read along the rows alone the
        // side is empty.
        let striped = drawn(432, 350, |x, y| {
            ((40..390).contains(&x) && (100..300).contains(&y)).then_some(if (120..160).contains(&y) { 6 } else { 178 })
        });
        let ink = ink_fraction_on_dark(&striped).expect("a card is there");
        assert!(ink > 0.9, "a tile inside the stripe is all print: {ink}");
    }

    #[test]
    fn the_dark_margin_is_a_physical_size() {
        assert_eq!(dark_margin_px(Some(100)), 30);
        assert_eq!(dark_margin_px(Some(300)), 90);
        assert_eq!(dark_margin_px(Some(600)), 180);
        assert_eq!(
            dark_margin_px(Some(75)),
            MARGIN_PX,
            "never less than every other trim keeps"
        );
        // Not known: the widest, so the card is never cut closer than meant.
        assert_eq!(dark_margin_px(None), 180);
        assert_eq!(dark_margin_px(Some(0)), 180);
        assert_eq!(
            dark_margin_px(Some(u32::MAX)),
            u32::MAX / 100,
            "an absurd header cannot overflow"
        );

        // The same card comes out the same physical size at either resolution.
        let size_in_inches = |dpi: u32| {
            let cropped = crop_to_document(&Scene::new(dpi, Side::Blank).image(), Background::Dark, Some(dpi));
            (
                f64::from(cropped.width()) / f64::from(dpi),
                f64::from(cropped.height()) / f64::from(dpi),
            )
        };
        let (low, high) = (size_in_inches(100), size_in_inches(600));
        assert!(
            (low.0 - high.0).abs() < 0.06 && (low.1 - high.1).abs() < 0.06,
            "{low:?} in at 100 dpi, {high:?} in at 600"
        );
    }

    /// A card at 300 dpi, rows 300 to 899, whose first `band` rows are at
    /// `level` with a logo too small to make a line of light body.
    fn banded_card(band: u32, level: u8) -> DynamicImage {
        drawn(1296, 1200, |x, y| {
            let on_card = (120..1170).contains(&x) && (300..900).contains(&y);
            let in_band = y.saturating_sub(300) < band;
            let on_logo = (150..180).contains(&x) && (312..332).contains(&y);
            on_card.then_some(match (in_band, on_logo) {
                (true, true) => 180,
                (true, false) => level,
                (false, _) => 176,
            })
        })
    }

    #[test]
    fn a_dark_band_with_a_small_logo_at_a_cards_edge_is_kept() {
        // half an inch of navy header, wider than the
        // margin. The light body starts below it.
        let image = banded_card(150, 30);
        let (_, body_top, ..) = light_body_on_dark(&image, DARK_TOLERANCE).expect("a body");
        assert!(
            body_top >= 448,
            "the band is not light: the body starts at row {body_top}"
        );

        let (_, top, _, height) = document_bounds_on_dark(&image, Some(300)).expect("a card is there");
        let bottom = top + height;
        assert!(
            (206..=214).contains(&top),
            "the band and the margin above it: row {top}"
        );
        assert!((980..=990).contains(&bottom), "and the card's other edge: row {bottom}");
        // White below its header, the side is still not blank.
        let ink = ink_fraction_on_dark(&image).expect("a card is there");
        assert!((0.2..0.3).contains(&ink), "the band is a quarter of the card: {ink}");
    }

    #[test]
    fn a_band_as_black_as_the_backing_is_kept_by_the_margin() {
        // Nothing tells this one from the backing; up to the margin's width
        // it is kept all the same.
        let (_, top, ..) = document_bounds_on_dark(&banded_card(75, 4), Some(300)).expect("a card is there");
        assert!(top <= 300, "the whole band is kept: the box starts at row {top}");
    }

    /// A 3.5 x 2 in white card whose top 0.8 in is printed at `level`, barely
    /// above the backing, with a light logo 0.2 x 0.04 in that starts
    /// `logo_top` inches down the card.
    fn black_headed_card(dpi: u32, level: u8, logo_top: f64) -> DynamicImage {
        let px = |inches: f64| inches * f64::from(dpi);
        let scene = Scene::new(dpi, Side::Blank);
        let (width, height) = scene.frame_px();
        let (left, top, right, bottom) = scene.card_box();
        drawn(width, height, |x, y| {
            let (x, y) = (f64::from(x), f64::from(y));
            let on_card = (left..right).contains(&x) && (top..bottom).contains(&y);
            let in_band = y - top < px(0.8);
            let on_logo =
                (px(0.3)..px(0.5)).contains(&(x - left)) && (px(logo_top)..px(logo_top + 0.04)).contains(&(y - top));
            on_card.then_some(match (in_band, on_logo) {
                (true, true) => 180,
                (true, false) => level,
                (false, _) => 176,
            })
        })
    }

    #[test]
    fn a_light_logo_on_a_band_as_black_as_the_backing_is_kept_and_is_print() {
        // solid black reads 12-22 on the measured card, too
        // near the backing to be told from it. The logo was cut off with the
        // band, and the side, white below it, was then offered as blank.
        // High on the band, and right above the white, where what it adds to the
        // box is too little to be a band. At 100 dpi that second gap is under
        // one sampling step, and the logo reads as the white's own edge.
        for (dpi, tops) in [(100, [0.1, 0.6]), (300, [0.1, 0.73]), (600, [0.1, 0.73])] {
            for level in [4, 14, 18] {
                for logo_top in tops {
                    let what = format!("{dpi} dpi, band at {level}, logo {logo_top} in down");
                    let image = black_headed_card(dpi, level, logo_top);
                    let (_, card_top, ..) = Scene::new(dpi, Side::Blank).card_box();
                    let logo = logo_top.mul_add(f64::from(dpi), card_top);
                    let (_, body_top, ..) = light_body_on_dark(&image, DARK_TOLERANCE).expect("a body");
                    assert!(f64::from(body_top) > logo, "{what}: the logo is not in the light body");

                    let (_, top, ..) = document_bounds_on_dark(&image, Some(dpi)).expect("a card is there");
                    assert!(
                        f64::from(top) <= logo,
                        "{what}: the box starts at row {top}, the logo at {logo}"
                    );
                    let trimmed = crop_to_document(&image, Background::Dark, Some(dpi));
                    for page in [&image, &trimmed] {
                        let ink = ink_fraction_on_dark(page);
                        assert!(ink.is_none_or(|ink| ink > 0.05), "{what}: read {ink:?}");
                    }
                }
            }
        }
    }

    /// A blank card with `characters` of heavy type on one line: cells
    /// 0.07 x 0.1 in of two uprights and a bar, starting `down` inches from the
    /// card's top.
    fn one_line_card(dpi: u32, characters: u32, down: f64) -> DynamicImage {
        let scene = Scene::new(dpi, Side::Blank);
        let (left, top, ..) = scene.card_box();
        let (width, height) = scene.frame_px();
        DynamicImage::ImageLuma8(GrayImage::from_fn(width, height, |x, y| {
            let across = (f64::from(x) - left) / f64::from(dpi) - 0.5;
            let below = (f64::from(y) - top) / f64::from(dpi) - down;
            let on_line = (0.0..0.07 * f64::from(characters)).contains(&across) && (0.0..0.1).contains(&below);
            let in_cell = across.rem_euclid(0.07);
            let on_stroke = in_cell < 0.013 || (0.04..0.053).contains(&in_cell) || (in_cell < 0.053 && below < 0.013);
            Luma([if on_line && on_stroke { 20 } else { scene.level(x, y) }])
        }))
    }

    #[test]
    fn one_short_line_of_print_is_not_a_blank_side() {
        // an insurance card's back with one phone number
        // on it. Divided by the whole card that is under the app's 2%
        // (`BLANK_INK_FRACTION`), and the side was offered for deletion.
        for dpi in [100, 300, 600] {
            // Down a whole tile, so the line also falls across two of them.
            for down in [0.8, 0.85, 0.9, 0.95, 1.0] {
                let what = format!("{dpi} dpi, {down} in down");
                let image = one_line_card(dpi, 20, down);
                let gray = image.to_luma8();
                let (left, top, right, bottom) = Scene::new(dpi, Side::Blank).card_box();
                let (mut card, mut dark) = (0_u32, 0_u32);
                for (x, y, level) in gray.enumerate_pixels() {
                    if (left + 2.0..right - 2.0).contains(&f64::from(x))
                        && (top + 2.0..bottom - 2.0).contains(&f64::from(y))
                    {
                        card += 1;
                        dark += u32::from(level.0[0] < 100);
                    }
                }
                let of_card = share_of(dark, card);
                assert!(
                    (0.002..0.015).contains(&of_card),
                    "{what}: {of_card} of the card is print"
                );
                let ink = ink_fraction_on_dark(&image).expect("a card is there");
                assert!(ink > 0.04, "{what}: read {ink}");
            }
        }
    }

    #[test]
    fn a_sliver_of_a_tile_cannot_make_a_side_read_printed() {
        // What a skewed card's edge leaves of a tile, with one shaded sample.
        let sliver = Tile {
            samples: 120,
            measured: 2,
            marked: 1,
        };
        assert!(sliver.marked_share() < 0.02, "read {}", sliver.marked_share());
    }

    #[test]
    fn one_light_patch_on_a_dark_card_is_not_taken_for_the_card() {
        // A dark card with a portrait on it: the patch is all that is light.
        // Cropping to it would file a piece of the card.
        let image = drawn(432, 350, |x, y| {
            let on_card = (40..390).contains(&x) && (100..300).contains(&y);
            let on_patch = (60..150).contains(&x) && (130..240).contains(&y);
            on_card.then_some(if on_patch { 176 } else { 12 })
        });
        assert!(
            light_body_on_dark(&image, DARK_TOLERANCE).is_some(),
            "the patch is seen"
        );
        assert_eq!(document_bounds_on_dark(&image, Some(100)), None);
        let cropped = crop_to_document(&image, Background::Dark, Some(100));
        assert_eq!((cropped.width(), cropped.height()), (432, 350), "unsure, so whole");
        assert_eq!(ink_fraction_on_dark(&image), None, "and not judged");
    }

    #[test]
    fn a_frame_too_small_to_measure_is_returned_whole() {
        for (width, height) in [(0, 0), (1, 1), (3, 200), (200, 3)] {
            let image = DynamicImage::ImageLuma8(GrayImage::from_pixel(width, height, Luma([180])));
            let cropped = crop_to_document(&image, Background::Dark, Some(100));
            assert_eq!((cropped.width(), cropped.height()), (width, height));
        }
    }

    #[test]
    fn the_light_rule_still_takes_a_single_sample() {
        // One dark sample on a lattice point, far from the block: on a white
        // backing that is content (a signature's flourish is this small).
        let mut page = GrayImage::from_pixel(400, 400, Luma([255]));
        for y in 40..80 {
            for x in 40..120 {
                page.put_pixel(x, y, Luma([10]));
            }
        }
        page.put_pixel(320, 300, Luma([10]));
        let page = DynamicImage::ImageLuma8(page);
        let expected = Some((16, 16, 329, 309));
        assert_eq!(content_bounds(&page, DEFAULT_TOLERANCE), expected);
        let cropped = crop_to_content(&page, DEFAULT_TOLERANCE);
        assert_eq!((cropped.width(), cropped.height()), (329, 309));
        // Asked by backing, a light page is the same call, whatever its dpi.
        for dpi in [None, Some(100), Some(600)] {
            assert_eq!(crop_to_document(&page, Background::Light, dpi), cropped);
        }
    }

    /// The four corner pixels' levels (first channel).
    fn corners(image: &DynamicImage) -> [u8; 4] {
        let rgba = image.to_rgba8();
        let (right, bottom) = (rgba.width().saturating_sub(1), rgba.height().saturating_sub(1));
        [(0, 0), (right, 0), (0, bottom), (right, bottom)].map(|(x, y)| rgba.get_pixel(x, y).0[0])
    }

    #[test]
    fn the_fill_is_exposed_and_the_default_is_still_white() {
        let page = DynamicImage::ImageLuma8(GrayImage::from_pixel(300, 200, Luma([3])));
        assert_eq!(corners(&apply_deskew(&page, 3.0)), [255; 4], "as before");
        assert_eq!(corners(&apply_deskew_filled(&page, 3.0, Background::Light)), [255; 4]);
        assert_eq!(corners(&apply_deskew_filled(&page, 3.0, Background::Dark)), [0; 4]);
        // Opaque either way: a transparent corner would be flattened to white later.
        let rgba = DynamicImage::ImageRgba8(RgbaImage::from_pixel(60, 40, image::Rgba([3, 3, 3, 255])));
        let turned = apply_deskew_filled(&rgba, 3.0, Background::Dark).to_rgba8();
        assert_eq!(turned.get_pixel(0, 0).0, [0, 0, 0, 255]);
    }

}

#[cfg(test)]
mod rotate_degrees_tests {
    use super::*;

    /// A white page with one black block near the top centre.
    fn marked() -> DynamicImage {
        let mut page = GrayImage::from_pixel(200, 300, Luma([255]));
        for y in 20..30 {
            for x in 95..105 {
                page.put_pixel(x, y, Luma([0]));
            }
        }
        DynamicImage::ImageLuma8(page)
    }

    fn mark_x(image: &DynamicImage) -> f64 {
        let gray = image.to_luma8();
        let (mut sum, mut count) = (0.0, 0.0);
        for (x, _, Luma([value])) in gray.enumerate_pixels() {
            if *value < 128 {
                sum += f64::from(x);
                count += 1.0;
            }
        }
        sum / count
    }

    #[test]
    fn quarter_turns_are_the_lossless_ones() {
        let page = marked();
        assert_eq!(rotate_degrees(&page, 0.0, Background::Light), page);
        assert_eq!(rotate_degrees(&page, 90.0, Background::Light), rotate(&page, Orientation::Clockwise90));
        assert_eq!(rotate_degrees(&page, 180.0, Background::Light), rotate(&page, Orientation::UpsideDown));
        assert_eq!(rotate_degrees(&page, -90.0, Background::Light), rotate(&page, Orientation::Anticlockwise90));
        assert_eq!(rotate_degrees(&page, 450.0, Background::Light), rotate(&page, Orientation::Clockwise90));
        assert_eq!(rotate_degrees(&page, f32::NAN, Background::Light), page);
    }

    #[test]
    fn a_small_positive_angle_turns_clockwise_and_grows_the_canvas() {
        let page = marked();
        let turned = rotate_degrees(&page, 10.0, Background::Light);
        assert!(turned.width() > page.width() && turned.height() > page.height());
        // Clockwise carries a mark at the top centre to the right of centre.
        let centre = f64::from(turned.width()) / 2.0;
        assert!(mark_x(&turned) > centre + 10.0, "mark at {} of {}", mark_x(&turned), turned.width());
        assert!(mark_x(&rotate_degrees(&page, -10.0, Background::Light)) < centre - 10.0);
    }

    #[test]
    fn an_angle_past_a_quarter_is_the_quarter_and_the_rest() {
        let page = marked();
        let direct = rotate_degrees(&page, 95.0, Background::Light);
        let stepped = rotate_degrees(&rotate(&page, Orientation::Clockwise90), 5.0, Background::Light);
        assert_eq!(direct, stepped);
    }

    #[test]
    fn the_new_corners_take_the_backing() {
        let page = DynamicImage::ImageLuma8(GrayImage::from_pixel(100, 100, Luma([128])));
        let light = rotate_degrees(&page, 20.0, Background::Light).to_luma8();
        let dark = rotate_degrees(&page, 20.0, Background::Dark).to_luma8();
        assert_eq!(light.get_pixel(0, 0).0, [255]);
        assert_eq!(dark.get_pixel(0, 0).0, [0]);
    }

    #[test]
    fn tidying_trims_a_page_padded_with_white_and_returns_png() {
        // A gray sheet with white below it, as a sheet-fed scanner pads one.
        let mut frame = GrayImage::from_pixel(400, 800, Luma([255]));
        for y in 0..300 {
            for x in 0..400 {
                frame.put_pixel(x, y, Luma([150]));
            }
        }
        let bytes = encode_png(&DynamicImage::ImageLuma8(frame)).unwrap();
        let tidied = decode(&tidy_page(&bytes, Some(300), &Tidy::default()).unwrap()).unwrap();
        assert_eq!(tidied.width(), 400);
        assert!(tidied.height() >= 300 && tidied.height() < 340, "{}", tidied.height());

        let turned = Tidy {
            rotate_degrees: 90.0,
            ..Tidy::default()
        };
        let tidied = decode(&tidy_page(&bytes, Some(300), &turned).unwrap()).unwrap();
        assert_eq!(tidied.height(), 400);
    }
}

#[cfg(test)]
mod gray_backing_tests {
    use super::*;

    const GRAY: [u8; 3] = [180, 186, 186];
    const CREAM: [u8; 3] = [236, 236, 206];

    /// A 600x1000 frame: gray backing, a cream sheet from x 100 to 499 and
    /// y 0 to 599, and white driver padding below row 600.
    fn frame() -> RgbImage {
        RgbImage::from_fn(600, 1000, |x, y| {
            image::Rgb(if y >= 600 {
                [255; 3]
            } else if (100..500).contains(&x) {
                CREAM
            } else {
                GRAY
            })
        })
    }

    #[test]
    fn the_backing_is_read_from_the_side_edges_and_padding_is_not_it() {
        assert_eq!(measure_backing(&DynamicImage::ImageRgb8(frame())), Some(GRAY));
    }

    #[test]
    fn a_frame_of_one_flat_colour_has_nothing_to_measure() {
        let white = RgbImage::from_pixel(600, 1000, image::Rgb([255; 3]));
        assert_eq!(measure_backing(&DynamicImage::ImageRgb8(white)), None);
        let paper = RgbImage::from_pixel(600, 1000, image::Rgb([252, 251, 250]));
        assert_eq!(measure_backing(&DynamicImage::ImageRgb8(paper)), None);
    }

    #[test]
    fn edges_that_are_not_one_colour_are_not_a_backing() {
        let busy = RgbImage::from_fn(600, 1000, |_, y| image::Rgb([u8::try_from(y % 200).unwrap(); 3]));
        assert_eq!(measure_backing(&DynamicImage::ImageRgb8(busy)), None);
    }

    #[test]
    fn the_sheet_is_boxed_without_its_backing_or_the_padding() {
        let cropped = crop_to_document(&DynamicImage::ImageRgb8(frame()), Background::Measured, Some(300));
        assert_eq!((cropped.width(), cropped.height()), (400, 600));
        assert_eq!(cropped.to_rgb8().get_pixel(0, 0).0, CREAM);
        assert_eq!(cropped.to_rgb8().get_pixel(399, 599).0, CREAM);
    }

    #[test]
    fn padding_darker_than_the_backing_is_padding_too() {
        // A Brother ADS-2700W pads with a flat gray darker than its backing.
        let mut padded = frame();
        for y in 600..1000 {
            for x in 0..600 {
                padded.put_pixel(x, y, image::Rgb([128; 3]));
            }
        }
        let padded = DynamicImage::ImageRgb8(padded);
        assert_eq!(measure_backing(&padded), Some(GRAY));
        assert_eq!(sheet_bounds_on_backing(&padded, GRAY, true), Some((100, 0, 400, 600)));
    }

    #[test]
    fn a_blank_sheet_is_still_a_sheet() {
        // Nothing is printed on it; the light rule would call the frame empty
        // of ink and the sheet's own colour is all there is to find.
        let bounds = sheet_bounds_on_backing(&DynamicImage::ImageRgb8(frame()), GRAY, true);
        assert_eq!(bounds, Some((100, 0, 400, 600)));
    }

    #[test]
    fn a_sensor_streak_beside_the_sheet_is_not_its_edge() {
        let mut streaked = frame();
        for y in 0..600 {
            for x in 40..43 {
                streaked.put_pixel(x, y, image::Rgb([90; 3]));
            }
        }
        let bounds = sheet_bounds_on_backing(&DynamicImage::ImageRgb8(streaked), GRAY, true);
        assert_eq!(bounds, Some((100, 0, 400, 600)));
    }

    #[test]
    fn a_band_of_backing_colour_across_the_sheet_does_not_cut_it_in_two() {
        let mut banded = frame();
        for y in 250..330 {
            for x in 100..500 {
                banded.put_pixel(x, y, image::Rgb(GRAY));
            }
        }
        let bounds = sheet_bounds_on_backing(&DynamicImage::ImageRgb8(banded), GRAY, true);
        assert_eq!(bounds, Some((100, 0, 400, 600)));
    }

    #[test]
    fn a_frame_that_is_all_backing_has_no_sheet_and_is_returned_whole() {
        let empty = DynamicImage::ImageRgb8(RgbImage::from_pixel(600, 1000, image::Rgb(GRAY)));
        assert_eq!(sheet_bounds_on_backing(&empty, GRAY, true), None);
        assert_eq!(crop_to_document(&empty, Background::Measured, None), empty);
    }

    /// A white page on a white backing, with noise so that no row is flat,
    /// and ruled lines of print.
    fn white_page() -> DynamicImage {
        let mut page = RgbImage::from_fn(600, 1000, |x, y| {
            let level = 250 + u8::try_from((x * 7 + y * 13) % 5).unwrap();
            image::Rgb([level; 3])
        });
        for line in 0..20 {
            let y = 200 + line * 30;
            for row in y..y + 4 {
                for x in 100..500 {
                    page.put_pixel(x, row, image::Rgb([20; 3]));
                }
            }
        }
        DynamicImage::ImageRgb8(page)
    }

    #[test]
    fn white_paper_on_a_white_backing_is_trimmed_as_a_light_backing_trims_it() {
        // The print differs from the backing, but print is not a sheet.
        let page = white_page();
        assert!(measure_backing(&page).is_some());
        assert_eq!(
            crop_to_document(&page, Background::Measured, None),
            crop_to_document(&page, Background::Light, None)
        );
    }

    #[test]
    fn a_coloured_sheet_on_a_white_backing_is_trimmed_by_the_light_rules() {
        // It could be boxed, but not safely: nothing tells this frame from a
        // white page that fills it and carries a tinted panel.
        let frame = DynamicImage::ImageRgb8(RgbImage::from_fn(600, 1000, |x, y| {
            let level = 250 + u8::try_from((x * 7 + y * 13) % 5).unwrap();
            image::Rgb(if (100..500).contains(&x) && y < 600 { CREAM } else { [level; 3] })
        }));
        assert_eq!(frame_backing(&frame), FrameBacking::Light);
        let cropped = crop_to_document(&frame, Background::Measured, None);
        let light = crop_to_document(&frame, Background::Light, None);
        assert_eq!((cropped.width(), cropped.height()), (light.width(), light.height()));
    }

    #[test]
    fn edges_that_measure_black_get_the_dark_rules() {
        let frame = DynamicImage::ImageRgb8(RgbImage::from_fn(432, 690, |x, y| {
            let level = u8::try_from((x * 7 + y * 13) % 5).unwrap();
            image::Rgb(if (40..390).contains(&x) && (30..230).contains(&y) { [176; 3] } else { [level; 3] })
        }));
        assert_eq!(frame_backing(&frame), FrameBacking::Dark);
        let cropped = crop_to_document(&frame, Background::Measured, Some(100));
        let dark = crop_to_document(&frame, Background::Dark, Some(100));
        assert_eq!((cropped.width(), cropped.height()), (dark.width(), dark.height()));
        assert!(cropped.height() < 400 && cropped.height() >= 200, "{}", cropped.height());
    }

    #[test]
    fn a_gray_backing_is_a_tone_and_the_sheet_is_boxed_against_it() {
        let frame = DynamicImage::ImageRgb8(frame());
        assert_eq!(frame_backing(&frame), FrameBacking::Tone(GRAY));
        let cropped = crop_to_frame_backing(&frame, FrameBacking::Tone(GRAY), None);
        assert_eq!((cropped.width(), cropped.height()), (400, 600));
    }

    /// A letter page at 200 dpi that fills the frame, on a white backing: a
    /// short header, a large tinted panel, a page number.
    fn white_page_with_a_panel() -> DynamicImage {
        let mut page = RgbImage::from_fn(1700, 2200, |x, y| {
            let level = 250 + u8::try_from((x * 7 + y * 13) % 5).unwrap();
            image::Rgb([level; 3])
        });
        let mut fill = |xs: std::ops::Range<u32>, ys: std::ops::Range<u32>, colour: [u8; 3]| {
            for y in ys {
                for x in xs.clone() {
                    page.put_pixel(x, y, image::Rgb(colour));
                }
            }
        };
        fill(150..210, 120..140, [20; 3]); // a short header
        fill(150..1550, 500..1600, [200, 215, 235]); // the panel
        fill(830..870, 2080..2100, [20; 3]); // the page number
        DynamicImage::ImageRgb8(page)
    }

    #[test]
    fn a_white_page_with_a_tinted_panel_keeps_its_header_and_its_page_number() {
        // Reported in review, 2026-12-22: the sheet fills the frame, so its
        // own white edges are what is measured, the panel is solid enough to
        // pass for a sheet, and the header and page number each mark under a
        // twentieth of their rows. Boxing the panel drops both.
        let page = white_page_with_a_panel();
        assert_eq!(frame_backing(&page), FrameBacking::Light);
        let cropped = crop_to_document(&page, Background::Measured, Some(200));
        let light = crop_to_document(&page, Background::Light, Some(200));
        assert_eq!((cropped.width(), cropped.height()), (light.width(), light.height()));
        assert!(cropped.height() > 1900, "{}: header to page number", cropped.height());
        // And asked directly, a white backing has no sheet to find.
        assert_eq!(sheet_bounds_on_backing(&page, [252; 3], true), None);
    }

    #[test]
    fn the_default_tidy_measures() {
        assert_eq!(Tidy::default().background, Background::Measured);
    }

    #[test]
    fn a_skewed_sheet_is_straightened_and_boxed_again_with_no_wedges_left() {
        // A sheet on backing alone, with text-like rules so that its skew can
        // be measured; skewed; and only then padded with white below, as a
        // driver pads the frame and not the sheet.
        let mut scene = RgbImage::from_fn(600, 700, |x, y| {
            image::Rgb(if (100..500).contains(&x) && (50..650).contains(&y) {
                CREAM
            } else {
                GRAY
            })
        });
        for line in 0..25 {
            let y = 90 + line * 20;
            for row in y..y + 5 {
                for x in 130..470 {
                    scene.put_pixel(x, row, image::Rgb([40, 60, 70]));
                }
            }
        }
        let skewed = rotate_degrees_colored(&DynamicImage::ImageRgb8(scene), 3.0, GRAY).to_rgb8();
        let padded = RgbImage::from_fn(skewed.width(), skewed.height() + 300, |x, y| {
            if y < skewed.height() {
                *skewed.get_pixel(x, y)
            } else {
                image::Rgb([255; 3])
            }
        });
        let bytes = encode_png(&DynamicImage::ImageRgb8(padded)).unwrap();
        let options = Tidy {
            background: Background::Measured,
            deskew: true,
            ..Tidy::default()
        };
        let tidied = decode(&tidy_page(&bytes, Some(300), &options).unwrap()).unwrap().to_rgb8();
        // The sheet was 400 wide and 600 long.
        assert!(tidied.width().abs_diff(400) <= 12, "{}", tidied.width());
        assert!(tidied.height().abs_diff(600) <= 12, "{}", tidied.height());
        // No backing and no fill left in the corners, a few pixels in.
        for (x, y) in [(8, 8), (tidied.width() - 9, 8), (8, tidied.height() - 9), (tidied.width() - 9, tidied.height() - 9)] {
            let pixel = tidied.get_pixel(x, y).0;
            assert!(!is_backing(pixel, GRAY) && pixel != [255; 3], "{pixel:?} at {x},{y}");
        }
    }
}

#[cfg(test)]
mod edge_skew_tests {
    use super::*;

    const GRAY: [u8; 3] = [178, 186, 185];

    /// A card on gray backing, turned `degrees` clockwise, in its own frame.
    fn card(degrees: f32) -> DynamicImage {
        let scene = RgbImage::from_fn(900, 700, |x, y| {
            image::Rgb(if (150..750).contains(&x) && (160..540).contains(&y) {
                // Paper with a printed block, so the card is not one flat colour.
                if (200..400).contains(&x) && (220..300).contains(&y) { [40, 50, 60] } else { [236, 236, 215] }
            } else {
                GRAY
            })
        });
        rotate_degrees_colored(&DynamicImage::ImageRgb8(scene), degrees, GRAY)
    }

    #[test]
    fn a_skewed_card_is_measured_from_its_edges_either_way_round() {
        for turned in [-12.0_f32, -4.0, -1.0, 1.0, 2.5, 7.0, 15.0] {
            let measured = estimate_edge_skew(&card(turned), GRAY).unwrap_or(f32::NAN);
            assert!((measured - turned).abs() < 0.35, "turned {turned}, measured {measured}");
        }
    }

    #[test]
    fn a_straight_card_and_an_empty_frame_have_no_skew_to_report() {
        assert_eq!(estimate_edge_skew(&card(0.0), GRAY), None);
        assert_eq!(estimate_edge_skew(&card(0.1), GRAY), None, "under the floor");
        let empty = DynamicImage::ImageRgb8(RgbImage::from_pixel(600, 400, image::Rgb(GRAY)));
        assert_eq!(estimate_edge_skew(&empty, GRAY), None);
    }

    #[test]
    fn it_still_measures_after_a_crop_to_the_box_around_the_card() {
        // What the capture pipeline hands it: the bounding box, backing only
        // in the corners.
        let frame = card(5.0);
        let (x, y, width, height) = sheet_bounds_on_backing(&frame, GRAY, false).unwrap();
        let boxed = frame.crop_imm(x, y, width, height);
        let measured = estimate_edge_skew(&boxed, GRAY).unwrap();
        assert!((measured - 5.0).abs() < 0.35, "{measured}");

        // And straightening by it leaves a card with no backing in its box.
        let straight = rotate_degrees_colored(&boxed, -measured, GRAY);
        let (_, _, width, height) = sheet_bounds_on_backing(&straight, GRAY, false).unwrap();
        assert!(width.abs_diff(600) <= 8 && height.abs_diff(380) <= 8, "{width}x{height}");
    }

    #[test]
    fn a_pale_card_and_a_steep_one_come_back_their_own_size() {
        // Pale blue-gray, a little past the backing's tolerance, and cream.
        for tone in [[200_u8, 210, 215], [236, 236, 215]] {
            for turned in [3.0_f32, 15.0] {
                let scene = RgbImage::from_fn(900, 700, |x, y| {
                    image::Rgb(if (150..750).contains(&x) && (160..540).contains(&y) { tone } else { GRAY })
                });
                let frame = rotate_degrees_colored(&DynamicImage::ImageRgb8(scene), turned, GRAY);
                let (x, y, width, height) = sheet_bounds_on_backing(&frame, GRAY, false).unwrap();
                let boxed = frame.crop_imm(x, y, width, height);
                let measured = estimate_edge_skew(&boxed, GRAY).unwrap();
                assert!((measured - turned).abs() < 0.35, "{tone:?} turned {turned}: {measured}");
                let straight = rotate_degrees_colored(&boxed, -measured, GRAY);
                let (_, _, width, height) = sheet_bounds_on_backing(&straight, GRAY, false).unwrap();
                assert!(width.abs_diff(600) <= 8 && height.abs_diff(380) <= 8, "{tone:?} turned {turned}: {width}x{height}");
            }
        }
    }

    #[test]
    fn a_card_the_colour_of_the_backing_cannot_be_measured() {
        // Within the backing's tolerance: there is no edge to find, and the
        // card is left alone (it is not trimmed either).
        let scene = RgbImage::from_fn(900, 700, |x, y| {
            image::Rgb(if (150..750).contains(&x) && (160..540).contains(&y) { [190, 198, 197] } else { GRAY })
        });
        let frame = rotate_degrees_colored(&DynamicImage::ImageRgb8(scene), 5.0, GRAY);
        assert_eq!(estimate_edge_skew(&frame, GRAY), None);
    }

    #[test]
    fn backing_left_in_the_box_round_a_crooked_sheet_is_painted_white() {
        // A white sheet with a block of print, two degrees crooked.
        let scene = RgbImage::from_fn(1000, 1300, |x, y| {
            image::Rgb(if (100..900).contains(&x) && (100..1200).contains(&y) {
                if (200..600).contains(&x) && (300..340).contains(&y) { [30, 30, 30] } else { [250, 250, 246] }
            } else {
                GRAY
            })
        });
        let frame = rotate_degrees_colored(&DynamicImage::ImageRgb8(scene), 2.0, GRAY);
        let (x, y, width, height) = sheet_bounds_on_backing(&frame, GRAY, false).unwrap();
        let boxed = frame.crop_imm(x, y, width, height);
        let backing_in = |image: &DynamicImage| image.to_rgb8().pixels().filter(|pixel| is_backing(pixel.0, GRAY)).count();
        let dark_in = |image: &DynamicImage| image.to_luma8().pixels().filter(|pixel| pixel.0[0] < 100).count();
        assert!(backing_in(&boxed) > 5_000, "wedges to begin with");

        let cleared = clear_backing_residue(&boxed, GRAY);
        assert_eq!((cleared.width(), cleared.height()), (boxed.width(), boxed.height()));
        // What is left is the blended rim of the print, which passes through
        // the backing's gray on its way from black to white.
        assert!(backing_in(&cleared) < 300, "{} left", backing_in(&cleared));
        assert_eq!(dark_in(&cleared), dark_in(&boxed), "the print is untouched");
        assert_eq!(cleared.color(), boxed.color());

        // A sheet darker than the backing all the way in is not "residue".
        let dark_sheet = DynamicImage::ImageRgb8(RgbImage::from_pixel(400, 400, image::Rgb([90, 90, 90])));
        assert_eq!(clear_backing_residue(&dark_sheet, GRAY).as_bytes(), dark_sheet.as_bytes());
    }

    #[test]
    fn something_that_is_not_a_rectangle_is_not_straightened() {
        // A triangle: its top edge and its left edge say different things.
        let scene = RgbImage::from_fn(600, 600, |x, y| {
            image::Rgb(if y > 100 && y < 500 && x > 100 && x < 100 + (y - 100) { [236; 3] } else { GRAY })
        });
        assert_eq!(estimate_edge_skew(&DynamicImage::ImageRgb8(scene), GRAY), None);
    }
}
