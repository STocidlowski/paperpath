//! From what a scanner delivered to pages worth keeping.
//!
//! [`ScannerBackend::acquire`](crate::ScannerBackend::acquire) hands back
//! frames: a sheet with the scanner's backing around it, padded to the scan
//! length, possibly upside down. [`prepare`] is everything an application
//! does to those before a person sees them:
//!
//! 1. decode each frame, keeping one that will not decode so the gap shows;
//! 2. decide what the frames were scanned against ([`image_ops::frame_backing`]), once for a card so
//!    that its two sides are treated alike;
//! 3. trim to the document;
//! 4. for a document, measure a skew and an orientation to *offer* (nothing is turned on an
//!    estimate);
//! 5. measure how much of the page is printed, for blank-side detection ([`looks_blank`]);
//! 6. decide whether a gray page's paper can be lifted to white, and build a thumbnail;
//! 7. with the `license` feature, read a card's barcode, turn every side of the card upright from
//!    what the read says about how it was fed, and take a picture from its face.
//!
//! Nothing here touches hardware, a file or a network: bytes in, plain data
//! out. Like every call in this crate it blocks, and a 300 dpi page is tens of
//! megabytes decoded, so run it off the UI thread and build this crate
//! optimized (see the crate docs).

use image::DynamicImage;

use crate::{
    ScannedPage,
    dpi::header_dpi,
    image_ops::{
        self,
        Background,
        FrameBacking,
        Orientation,
        SkewEstimate,
    },
};

/// How far below pure white a sample must fall to count as print.
///
/// Firmer than [`image_ops::DEFAULT_TOLERANCE`], which asks the looser
/// question "is this not paper?" so that a crop keeps a faint edge: at 24 it
/// counts everything under 231, and on a scanned sheet that includes the
/// illumination gradient. This asks "is there something printed here?", and
/// it is the level [`BLANK_INK_FRACTION`] was measured at.
pub const INK_LEVEL: u8 = 200;

/// A page with less than this share of its samples printed is probably a
/// blank side.
///
/// From one measured duplex pass over two one-sided pages on a white-backed
/// scanner: the printed fronts read 8.36% and 13.38%, the blank backs 0.86%
/// and 1.20%. Two percent sits above both blanks and far below the lighter
/// front. A blank page is never at zero: dust, the shadow where the sheet
/// stops short of the scan window, and sensor noise all read as a fraction of
/// a percent of print. On a black-backed scanner the share is that of the
/// document's most densely printed part and this threshold is applied
/// unchanged; no blank side from one has been measured.
pub const BLANK_INK_FRACTION: f32 = 0.02;

/// What [`ink_fraction`] reports for a page on a black backing that cannot be
/// judged blank or not (no document was found, or one printed dark all over):
/// all of it, so that [`looks_blank`] never flags it. A dark card on a black
/// backing is the likely way to get here, and calling that blank invites
/// deleting a real side.
pub const NO_DOCUMENT_INK: f32 = 1.0;

/// Sample every nth pixel each way when measuring print. The share is a
/// statistic, not a count, and this is far more than a two-percent decision
/// needs.
const INK_SAMPLE_STRIDE: usize = 2;

/// Longest edge of a page's thumbnail unless [`CaptureOptions`] says another.
pub const DEFAULT_THUMBNAIL_EDGE: u32 = 220;

/// Longest edge of a card's picture unless [`CaptureOptions`] says another.
pub const DEFAULT_PHOTO_EDGE: u32 = 640;

/// Whether a page with this [`ink_fraction`] is probably a blank side.
/// Strictly below [`BLANK_INK_FRACTION`].
#[must_use]
pub fn looks_blank(ink_fraction: f32) -> bool {
    ink_fraction < BLANK_INK_FRACTION
}

/// The share of a trimmed page that is printed, 0.0 to 1.0.
///
/// On a light page: the share of samples under [`INK_LEVEL`], leaving out the
/// scanner's backing where a strip of it is left along an edge of the trim
/// (a short dark run from the very edge of a row or column). On a
/// [`Background::Dark`] one that question has no meaning (the backing is
/// black and so is ink), so the document is measured instead
/// ([`image_ops::ink_fraction_on_dark`]); a side that cannot be judged there
/// reads [`NO_DOCUMENT_INK`], not zero, because "nothing was found" is not
/// "this side is blank".
#[must_use]
pub fn ink_fraction(image: &DynamicImage, background: Background) -> f32 {
    if background == Background::Dark {
        return image_ops::ink_fraction_on_dark(image).unwrap_or(NO_DOCUMENT_INK);
    }
    let gray = image.to_luma8();
    let (width, height) = (gray.width(), gray.height());
    let is_dark = |x: u32, y: u32| gray.get_pixel(x, y).0[0] < INK_LEVEL;
    // How much of each line's start and end is backing (see `edge_residue`).
    let left: Vec<u32> = (0..height).map(|y| edge_residue(width, |x| is_dark(x, y))).collect();
    let right: Vec<u32> = (0..height).map(|y| edge_residue(width, |x| is_dark(width - 1 - x, y))).collect();
    let top: Vec<u32> = (0..width).map(|x| edge_residue(height, |y| is_dark(x, y))).collect();
    let bottom: Vec<u32> = (0..width).map(|x| edge_residue(height, |y| is_dark(x, height - 1 - y))).collect();

    let mut sampled = 0_u32;
    let mut dark = 0_u32;
    for y in (0..height).step_by(INK_SAMPLE_STRIDE) {
        for x in (0..width).step_by(INK_SAMPLE_STRIDE) {
            let residue = x < left[y as usize]
                || width - 1 - x < right[y as usize]
                || y < top[x as usize]
                || height - 1 - y < bottom[x as usize];
            if residue {
                continue;
            }
            sampled = sampled.saturating_add(1);
            if is_dark(x, y) {
                dark = dark.saturating_add(1);
            }
        }
    }
    if sampled == 0 {
        return 0.0;
    }
    // Both counts are far inside f64's exact range.
    #[allow(clippy::cast_possible_truncation)]
    let share = (f64::from(dark) / f64::from(sampled)) as f32;
    share
}

/// The most of a line, from either end, that is taken for backing and not
/// print: a twentieth of it. A sheet three degrees crooked in its box leaves
/// less.
const EDGE_RESIDUE_SHARE: u32 = 20;

/// How many samples at the start of a line are the scanner's backing and not
/// the page: the unbroken dark run from the very edge, when it is short.
///
/// A trim is a box, and a sheet is never quite square in it: wedges of gray
/// backing and the shadow at the sheet's edge are left along the sides. On a
/// measured blank side they were all of the "print" there was (3.1% of the
/// page on a Brother ADS-2700W, against a 2% threshold) and the interior read
/// zero. A run longer than the cap is print that reaches the edge, and none
/// of it is skipped.
fn edge_residue(length: u32, is_dark_at: impl Fn(u32) -> bool) -> u32 {
    let cap = length / EDGE_RESIDUE_SHARE;
    let run = (0..length).take_while(|position| is_dark_at(*position)).take(cap as usize + 1).count() as u32;
    if run > cap { 0 } else { run }
}

/// The resolution a page was delivered at: what the backend said, else what
/// the page's own header says.
#[must_use]
pub fn delivered_dpi(page: &ScannedPage) -> Option<u32> {
    page.delivered_dpi.or_else(|| header_dpi(&page.bytes))
}

/// Whether two resolutions are the same within 2%: the slack a
/// pixels-per-metre header needs (300 dpi is stored as 11,811 per metre).
#[must_use]
pub const fn same_dpi(delivered: u32, asked: u32) -> bool {
    delivered.abs_diff(asked).saturating_mul(50) <= asked
}

/// How the resolution an acquisition delivered compares with the one asked
/// for, across the pages that say ([`delivered_dpi`]).
///
/// A scanner does not always deliver what it accepted: a driver may round a
/// request to its optical resolution, or ignore it. An application that sizes
/// its output from the request needs to know before it keeps the pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveredResolution {
    /// Every page that says a resolution says the one asked for, or none of
    /// them says anything.
    AsAsked,
    /// Every page that says a resolution says this one, and it is not the one
    /// asked for.
    Other(u32),
    /// The pages disagree: some as asked and some not, or two different
    /// others. Carries the first resolution that was not the one asked for.
    Mixed(u32),
}

/// Compare what was delivered with what was asked for. Pages that say
/// nothing are not counted either way; use [`delivered_dpi`] to count them.
#[must_use]
pub fn delivered_resolution(pages: &[ScannedPage], requested: u32) -> DeliveredResolution {
    let said: Vec<u32> = pages.iter().filter_map(delivered_dpi).collect();
    let Some(&first) = said.iter().find(|dpi| !same_dpi(**dpi, requested)) else {
        return DeliveredResolution::AsAsked;
    };
    if said.iter().all(|dpi| same_dpi(*dpi, first)) {
        DeliveredResolution::Other(first)
    } else {
        DeliveredResolution::Mixed(first)
    }
}

/// What is being captured, which decides how the frames relate to each other.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CaptureKind {
    /// Sheets of a document. Each frame is its own sheet, and a skew and an
    /// orientation are measured to offer.
    #[default]
    Document,
    /// The sides of one card. The backing is decided once for all of them, no
    /// skew or orientation is estimated, and with the `license` feature the
    /// barcode can be read.
    Card,
}

/// How [`prepare`] treats a capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureOptions {
    /// Sheets or a card.
    pub kind: CaptureKind,
    /// What the scanner is *known* to have behind the page, when the
    /// application knows (see [`crate::backend::backing_of`]).
    /// [`Background::Measured`] (the default) and [`Background::Light`] both
    /// let each frame's own edges answer; only [`Background::Dark`] settles it
    /// for the job.
    pub background: Background,
    /// Trim each frame to its document.
    pub trim: bool,
    /// For a [`CaptureKind::Card`]: read the license barcode, turn the sides
    /// upright from it, and take a picture. Ignored without the `license`
    /// feature.
    pub read_license: bool,
    /// Lift a gray page's paper to white where it can be: how many grain
    /// widths below the paper level the lift starts
    /// ([`image_ops::whiten_threshold`]). `None` leaves pages as scanned.
    pub whiten_sigmas: Option<u8>,
    /// For a [`CaptureKind::Card`]: straighten a card that went through
    /// crooked, measuring its edges against the scanner's backing
    /// ([`image_ops::estimate_edge_skew`]). Needs `trim`, and a backing the
    /// card can be told from. On by default; unlike a document's skew this is
    /// applied, because a card's edges are evidence and a crooked barcode is
    /// harder to read.
    pub straighten_cards: bool,
    /// Longest edge of each page's thumbnail, in pixels.
    pub thumbnail_edge: u32,
    /// Longest edge of a card's picture, in pixels.
    pub photo_edge: u32,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            kind: CaptureKind::Document,
            background: Background::Measured,
            trim: true,
            read_license: false,
            whiten_sigmas: None,
            straighten_cards: true,
            thumbnail_edge: DEFAULT_THUMBNAIL_EDGE,
            photo_edge: DEFAULT_PHOTO_EDGE,
        }
    }
}

/// One captured page, prepared.
///
/// Holds a person's document, so it is not `Serialize`, and `{:?}` prints
/// sizes and measurements, never pixels.
#[derive(Clone, PartialEq)]
pub struct PreparedPage {
    /// The page to keep: trimmed and, for a card, turned upright. Its bytes
    /// are the scanner's own when nothing had to change.
    pub page: ScannedPage,
    /// Whether the frame decoded. When it did not, the page is kept as
    /// delivered so the gap is visible, and nothing below was measured.
    pub decoded: bool,
    /// Pixel size of [`Self::page`], `[width, height]`; zero when not decoded.
    pub pixel_size: [u32; 2],
    /// RGBA thumbnail, as the page will look (whitened when it will be).
    pub thumbnail: Vec<u8>,
    /// Size of [`Self::thumbnail`], `[width, height]`.
    pub thumbnail_size: [usize; 2],
    /// The thumbnail before whitening, for showing a page kept unwhitened.
    /// Empty when the page is not whitened.
    pub original_thumbnail: Vec<u8>,
    /// The level from which this page's paper is lifted to white, decided on
    /// the page as captured; `None` when it is not whitened. The stored bytes
    /// are *not* whitened: pass this to [`image_ops::bake_page_whitened`].
    pub whiten_threshold: Option<u8>,
    /// Share of the page that is printed; see [`looks_blank`].
    pub ink_fraction: f32,
    /// What the page was trimmed and measured against: [`Background::Dark`]
    /// for a page on black, otherwise [`Background::Light`] (a mid-tone
    /// backing is gone once the page is trimmed to its sheet).
    pub background: Background,
    /// A skew worth correcting, measured on the frame; offered, never applied.
    pub straighten_suggestion: Option<SkewEstimate>,
    /// The quarter turn that would put a page of text upright; offered, never
    /// applied.
    pub rotation_suggestion: Option<Orientation>,
}

impl std::fmt::Debug for PreparedPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedPage")
            .field("page", &self.page)
            .field("decoded", &self.decoded)
            .field("pixel_size", &self.pixel_size)
            .field("thumbnail_size", &self.thumbnail_size)
            .field("whiten_threshold", &self.whiten_threshold)
            .field("ink_fraction", &self.ink_fraction)
            .field("background", &self.background)
            .field("straighten_suggestion", &self.straighten_suggestion)
            .field("rotation_suggestion", &self.rotation_suggestion)
            .finish_non_exhaustive()
    }
}

impl PreparedPage {
    /// Whether this is probably a blank side. A page that did not decode is
    /// never blank: nothing was measured.
    #[must_use]
    pub fn looks_blank(&self) -> bool {
        self.decoded && looks_blank(self.ink_fraction)
    }
}

/// The face of a card, downscaled: a picture of its holder's card to file or
/// show. `{:?}` prints its size, never the picture.
#[derive(Clone, PartialEq, Eq)]
pub struct CardPhoto {
    /// PNG bytes.
    pub bytes: Vec<u8>,
    /// Always `image/png`.
    pub content_type: &'static str,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl std::fmt::Debug for CardPhoto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CardPhoto")
            .field("bytes", &format_args!("<{} bytes>", self.bytes.len()))
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

/// How long each stage of [`prepare`] took across the whole capture, in
/// milliseconds. Zeros on a target with no clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureTiming {
    /// Decoding the frames.
    pub decode: u64,
    /// The skew estimates.
    pub skew: u64,
    /// The orientation estimates.
    pub orientation: u64,
    /// Measuring the backing and trimming.
    pub crop: u64,
    /// Reading the barcode.
    pub barcode: u64,
    /// Measuring print.
    pub ink: u64,
    /// Whitening decisions and thumbnails.
    pub thumbnail: u64,
    /// Re-encoding changed pages, and finishing a card.
    pub encode: u64,
}

/// A prepared capture.
///
/// Non-exhaustive: the `license` field exists only with that feature, and
/// features are unified across a build, so read the fields rather than
/// constructing one.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Capture {
    /// The pages, in the order the scanner delivered them; except that a
    /// two-sided card whose barcode was read has its face first, whichever
    /// way up it was fed.
    pub pages: Vec<PreparedPage>,
    /// The license read from a card's barcode, when one was asked for and
    /// found. Advisory: for a person to confirm.
    #[cfg(feature = "license")]
    pub license: Option<crate::license::AamvaRecord>,
    /// The card's face, upright, when a license was read and the capture has
    /// a side the barcode is not on.
    pub card_photo: Option<CardPhoto>,
    /// Where the time went.
    pub timing: CaptureTiming,
}

/// A monotonic clock that is simply absent where the platform has none.
#[derive(Clone, Copy)]
struct Stage(#[cfg(not(target_arch = "wasm32"))] std::time::Instant);

impl Stage {
    fn start() -> Self {
        Self(
            #[cfg(not(target_arch = "wasm32"))]
            std::time::Instant::now(),
        )
    }

    /// Add the time since [`Self::start`] to `total`.
    fn add_to(self, total: &mut u64) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let elapsed = u64::try_from(self.0.elapsed().as_millis()).unwrap_or(u64::MAX);
            *total = total.saturating_add(elapsed);
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = total;
        }
    }
}

/// What the whole job is trimmed against, when that is settled before any
/// frame is looked at on its own: dark, or [`None`] to let each frame answer.
///
/// A scanner known to be black-backed is dark. Otherwise the frames say, and
/// **a card is one job**: its two sides can look different (a face lying
/// against a side edge shows no even backing at all), so any side that
/// measures black makes every side dark. A document's sheets are each their
/// own frame.
fn job_backing(pages: &[ScannedPage], options: &CaptureOptions) -> Option<FrameBacking> {
    if options.background == Background::Dark {
        return Some(FrameBacking::Dark);
    }
    // Two small frames, decoded once more here; a document batch is not.
    let any_side_is_black = options.kind == CaptureKind::Card
        && pages.iter().any(|page| {
            image_ops::decode(&page.bytes).is_ok_and(|decoded| image_ops::frame_backing(&decoded) == FrameBacking::Dark)
        });
    any_side_is_black.then_some(FrameBacking::Dark)
}

/// Straighten a card that went through crooked, and trim it again.
///
/// `cropped` is the box around the card with backing still in its corners;
/// `frame` is what it was scanned against, and `decoded` the whole frame, from
/// which a black backing's own colour is read. The card's edges are measured
/// against that colour, the box is turned the other way with its new corners
/// filled to match, and the same trim is run again. A card on a white backing,
/// one already straight, and one whose edges disagree come back as they were.
fn straighten_card(cropped: DynamicImage, decoded: &DynamicImage, frame: FrameBacking, dpi: Option<u32>) -> DynamicImage {
    let backing = match frame {
        FrameBacking::Tone(tone) => tone,
        FrameBacking::Dark => image_ops::measure_backing(decoded).unwrap_or([0; 3]),
        FrameBacking::Light => return cropped,
    };
    let Some(angle) = image_ops::estimate_edge_skew(&cropped, backing) else {
        // Straight already, or its edges could not be measured against this
        // backing. Sizes and a colour only.
        log::debug!(
            "capture: a {}x{} card on backing {backing:?} is left as it lies",
            cropped.width(),
            cropped.height()
        );
        return cropped;
    };
    // An angle only: nothing about what is on the card.
    log::info!("capture: a card was turned {angle:.1} degrees and is straightened");
    let turned = image_ops::rotate_degrees_colored(&cropped, -angle, backing);
    match frame {
        FrameBacking::Tone(tone) => image_ops::sheet_bounds_on_backing(&turned, tone, false).map_or_else(
            || turned.clone(),
            |(x, y, width, height)| turned.crop_imm(x, y, width, height),
        ),
        other => image_ops::crop_to_frame_backing(&turned, other, dpi),
    }
}

/// A page's whitening decision and thumbnails:
/// `(threshold, thumbnail, width, height, original thumbnail)`.
type Thumbnails = (Option<u8>, Vec<u8>, usize, usize, Vec<u8>);

fn thumbnails(processed: &DynamicImage, options: &CaptureOptions) -> Thumbnails {
    let edge = options.thumbnail_edge.max(1);
    let threshold = options
        .whiten_sigmas
        .and_then(|sigmas| image_ops::whiten_threshold(processed, sigmas));
    let (original, width, height) = image_ops::thumbnail_rgba(processed, edge);
    match threshold {
        Some(level) => {
            let (whitened, _, _) = image_ops::thumbnail_rgba(&image_ops::apply_whiten(processed, level), edge);
            (threshold, whitened, width, height, original)
        }
        None => (None, original, width, height, Vec::new()),
    }
}

/// A frame that did not decode, kept as delivered.
const fn undecoded(page: ScannedPage, background: Background) -> PreparedPage {
    PreparedPage {
        page,
        decoded: false,
        pixel_size: [0, 0],
        thumbnail: Vec::new(),
        thumbnail_size: [0, 0],
        original_thumbnail: Vec::new(),
        whiten_threshold: None,
        ink_fraction: 0.0,
        background,
        straighten_suggestion: None,
        rotation_suggestion: None,
    }
}

/// Turn the frames of one acquisition into pages worth keeping. See the
/// module docs for the stages.
///
/// Never fails: a frame that cannot be decoded, or a changed page that cannot
/// be re-encoded, is kept as the scanner delivered it and logged by count, so
/// a capture is never shorter than what the scanner produced.
#[must_use]
pub fn prepare(pages: Vec<ScannedPage>, options: &CaptureOptions) -> Capture {
    let job = job_backing(&pages, options);
    let told = if options.background == Background::Dark {
        Background::Dark
    } else {
        Background::Light
    };
    let document = options.kind == CaptureKind::Document;
    let mut timing = CaptureTiming::default();
    let mut prepared = Vec::with_capacity(pages.len());
    #[cfg(feature = "license")]
    let mut license = None;
    #[cfg(feature = "license")]
    let mut card_turn: Option<(usize, Orientation)> = None;

    for page in pages {
        let stage = Stage::start();
        let decoded = image_ops::decode(&page.bytes);
        stage.add_to(&mut timing.decode);
        let Ok(decoded) = decoded else {
            log::warn!("capture: a page could not be decoded and is kept as delivered");
            prepared.push(undecoded(page, told));
            continue;
        };

        // Measured on the frame as captured, before any trim. Offered only:
        // an estimate never moves a pixel.
        let stage = Stage::start();
        let straighten_suggestion = document
            .then(|| image_ops::estimate_skew(&decoded))
            .filter(|estimate| estimate.should_correct());
        stage.add_to(&mut timing.skew);
        let stage = Stage::start();
        let rotation_suggestion = document
            .then(|| image_ops::estimate_orientation(&decoded).suggestion())
            .flatten();
        stage.add_to(&mut timing.orientation);

        let stage = Stage::start();
        let frame = job.unwrap_or_else(|| image_ops::frame_backing(&decoded));
        let background = if frame == FrameBacking::Dark {
            Background::Dark
        } else {
            Background::Light
        };
        let processed = if options.trim {
            let cropped = image_ops::crop_to_frame_backing(&decoded, frame, delivered_dpi(&page));
            match (options.kind, frame) {
                (CaptureKind::Card, _) if options.straighten_cards => {
                    straighten_card(cropped, &decoded, frame, delivered_dpi(&page))
                }
                // A document keeps the angle it was scanned at (straightening
                // is offered, not done), so the backing beside it is cleared
                // instead of cropped away.
                (CaptureKind::Document, FrameBacking::Tone(tone)) => image_ops::clear_backing_residue(&cropped, tone),
                _ => cropped,
            }
        } else {
            decoded
        };
        stage.add_to(&mut timing.crop);

        #[cfg(feature = "license")]
        if options.read_license && options.kind == CaptureKind::Card && license.is_none() {
            // Stop at the first side that yields a record: on a duplex pass
            // the barcode is on one side only.
            let stage = Stage::start();
            let read = crate::license::read_license_oriented(&processed);
            stage.add_to(&mut timing.barcode);
            match read {
                Ok((record, turn)) => {
                    // A count only: every value in the record is personal.
                    log::info!("capture: license barcode read, {} data elements", record.len());
                    license = Some(record);
                    card_turn = Some((prepared.len(), turn));
                }
                // Expected on a card's face, so not a warning.
                Err(error) => log::debug!("capture: no license barcode on this side: {error}"),
            }
        }

        let stage = Stage::start();
        let ink_fraction = ink_fraction(&processed, background);
        stage.add_to(&mut timing.ink);

        // Decided after print and skew read the original; the stored bytes
        // stay unwhitened, or a later bake would lift them twice.
        let stage = Stage::start();
        let (whiten_threshold, thumbnail, width, height, original_thumbnail) = thumbnails(&processed, options);
        stage.add_to(&mut timing.thumbnail);
        let pixel_size = [processed.width(), processed.height()];

        let stage = Stage::start();
        let page = if options.trim {
            match image_ops::encode_png(&processed) {
                Ok(bytes) => ScannedPage {
                    bytes,
                    content_type: "image/png",
                    delivered_dpi: page.delivered_dpi,
                },
                Err(error) => {
                    log::warn!("capture: a trimmed page could not be re-encoded and is kept as delivered: {error}");
                    page
                }
            }
        } else {
            page
        };
        stage.add_to(&mut timing.encode);

        prepared.push(PreparedPage {
            page,
            decoded: true,
            pixel_size,
            thumbnail,
            thumbnail_size: [width, height],
            original_thumbnail,
            whiten_threshold,
            ink_fraction,
            background,
            straighten_suggestion,
            rotation_suggestion,
        });
    }

    #[cfg(feature = "license")]
    let card_photo = card_turn.and_then(|(barcode_side, turn)| {
        let stage = Stage::start();
        let photo = finish_card(&mut prepared, barcode_side, turn, options);
        stage.add_to(&mut timing.encode);
        // The face goes first. Which side a duplex scanner delivers first
        // depends on which way up the card was fed, and the side with the
        // barcode is the back.
        if barcode_side == 0 && prepared.len() == 2 {
            prepared.swap(0, 1);
        }
        photo
    });
    #[cfg(not(feature = "license"))]
    let card_photo = None;

    log::info!(
        "capture: prepared {} page(s): decode={}ms skew={}ms orientation={}ms crop={}ms barcode={}ms ink={}ms thumbnail={}ms encode={}ms",
        prepared.len(),
        timing.decode,
        timing.skew,
        timing.orientation,
        timing.crop,
        timing.barcode,
        timing.ink,
        timing.thumbnail,
        timing.encode
    );

    Capture {
        pages: prepared,
        #[cfg(feature = "license")]
        license,
        card_photo,
        timing,
    }
}

/// A card's face as a picture: the page, downscaled.
#[cfg_attr(not(feature = "license"), allow(dead_code))]
fn card_photo(image: &DynamicImage, edge: u32) -> Option<CardPhoto> {
    let small = image_ops::downscale_to(image, edge.max(1));
    match image_ops::encode_png(&small) {
        Ok(bytes) => Some(CardPhoto {
            bytes,
            content_type: "image/png",
            width: small.width(),
            height: small.height(),
        }),
        Err(error) => {
            log::warn!("capture: could not encode a card's picture: {error}");
            None
        }
    }
}

/// Finish a card once its barcode has been read: put every side the right way
/// up, and take its picture.
///
/// * **Every side is turned upright**, in the stored page and its thumbnail alike. The barcode's
///   side needs `turn`. The other side of the same card went through the same way round: upside
///   down is upside down for both, and a card fed sideways shows its two faces turned opposite
///   ways, because a duplex scanner sees the back mirrored. Unlike a document's rotation
///   suggestion this is applied: a decoded barcode is evidence, not an estimate.
/// * **The picture is taken from a side the barcode is not on**, upright. The portrait is on a
///   card's face and the barcode on its back, so a card fed back first still gives the face, and a
///   scan of the back alone gives no picture rather than a barcode offered as one.
///
/// A side that cannot be decoded or written back is left as captured.
#[cfg(feature = "license")]
fn finish_card(
    prepared: &mut [PreparedPage],
    barcode_side: usize,
    turn: Orientation,
    options: &CaptureOptions,
) -> Option<CardPhoto> {
    let other_sides = match turn {
        Orientation::Clockwise90 => Orientation::Anticlockwise90,
        Orientation::Anticlockwise90 => Orientation::Clockwise90,
        same => same,
    };
    let mut photo = None;
    for (index, side) in prepared.iter_mut().enumerate() {
        let side_turn = if index == barcode_side { turn } else { other_sides };
        let wants_photo = photo.is_none() && index != barcode_side;
        if !side.decoded || (side_turn == Orientation::Upright && !wants_photo) {
            continue;
        }
        let Ok(decoded) = image_ops::decode(&side.page.bytes) else {
            continue;
        };
        let upright = image_ops::rotate(&decoded, side_turn);
        if side_turn != Orientation::Upright {
            match image_ops::encode_png(&upright) {
                Ok(bytes) => {
                    side.page.bytes = bytes;
                    side.page.content_type = "image/png";
                    let (whiten_threshold, thumbnail, width, height, original_thumbnail) =
                        thumbnails(&upright, options);
                    side.pixel_size = [upright.width(), upright.height()];
                    side.whiten_threshold = whiten_threshold;
                    side.thumbnail = thumbnail;
                    side.thumbnail_size = [width, height];
                    side.original_thumbnail = original_thumbnail;
                }
                Err(error) => {
                    log::warn!("capture: a turned card side could not be re-encoded: {error}");
                    continue;
                }
            }
        }
        if wants_photo {
            photo = card_photo(&upright, options.photo_edge);
        }
    }
    photo
}

#[cfg(test)]
mod tests {
    use image::{
        GrayImage,
        Luma,
        Rgb,
        RgbImage,
    };

    use super::*;

    fn png(image: &DynamicImage) -> ScannedPage {
        ScannedPage {
            bytes: image_ops::encode_png(image).unwrap(),
            content_type: "image/png",
            delivered_dpi: Some(300),
        }
    }

    fn stored(page: &PreparedPage) -> DynamicImage {
        image_ops::decode(&page.page.bytes).unwrap()
    }

    /// A short sheet as a gray-backed sheet-fed scanner delivers it: gray
    /// down both sides, the sheet, and a flat colour padded below.
    fn gray_backed_frame() -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_fn(600, 1000, |x, y| {
            Rgb(if y >= 600 {
                [128; 3]
            } else if (100..500).contains(&x) {
                // Paper, with a few ruled lines of print.
                if (130..470).contains(&x) && y % 40 < 4 { [30; 3] } else { [236, 236, 206] }
            } else {
                [178, 186, 185]
            })
        }))
    }

    /// A 3.5 x 2 in card at 100 dpi in a frame of near-black.
    fn card_on_black(printed: bool) -> DynamicImage {
        DynamicImage::ImageLuma8(GrayImage::from_fn(432, 690, |x, y| {
            let on_card = (40..390).contains(&x) && (30..230).contains(&y);
            let bar = printed && on_card && (60..370).contains(&x) && (y - 30) % 40 < 12;
            Luma([if bar {
                20
            } else if on_card {
                178
            } else {
                u8::try_from((x + y) % 7).unwrap()
            }])
        }))
    }

    #[test]
    fn a_sheet_is_trimmed_measured_and_thumbnailed() {
        let capture = prepare(vec![png(&gray_backed_frame())], &CaptureOptions::default());
        let [page] = capture.pages.as_slice() else {
            panic!("one frame in, one page out");
        };
        assert!(page.decoded);
        assert_eq!(page.pixel_size, [400, 600], "the sheet, without backing or padding");
        assert_eq!(page.background, Background::Light, "the backing is gone with the trim");
        let kept = stored(page);
        assert_eq!((kept.width(), kept.height()), (400, 600));
        assert!(!page.looks_blank(), "ruled lines are print: {}", page.ink_fraction);
        assert!(page.thumbnail_size[0] <= 220 && page.thumbnail_size[1] <= 220);
        assert_eq!(page.thumbnail.len(), page.thumbnail_size[0] * page.thumbnail_size[1] * 4);
        assert!(capture.card_photo.is_none());
    }

    #[test]
    fn untrimmed_pages_keep_the_scanners_own_bytes() {
        let frame = png(&gray_backed_frame());
        let options = CaptureOptions {
            trim: false,
            ..CaptureOptions::default()
        };
        let capture = prepare(vec![frame.clone()], &options);
        assert_eq!(capture.pages[0].page, frame);
        assert_eq!(capture.pages[0].pixel_size, [600, 1000]);
    }

    #[test]
    fn a_frame_that_will_not_decode_is_kept_and_is_never_blank() {
        let rubbish = ScannedPage {
            bytes: b"not an image".to_vec(),
            content_type: "image/png",
            delivered_dpi: None,
        };
        let capture = prepare(vec![rubbish.clone(), png(&gray_backed_frame())], &CaptureOptions::default());
        assert_eq!(capture.pages.len(), 2, "never shorter than what the scanner produced");
        assert!(!capture.pages[0].decoded);
        assert_eq!(capture.pages[0].page, rubbish);
        assert!(!capture.pages[0].looks_blank(), "nothing was measured");
        assert!(capture.pages[1].decoded);
    }

    #[test]
    fn a_blank_sheet_reads_blank_and_a_printed_one_does_not() {
        let blank = DynamicImage::ImageLuma8(GrayImage::from_pixel(400, 600, Luma([240])));
        let capture = prepare(vec![png(&blank), png(&gray_backed_frame())], &CaptureOptions::default());
        assert!(capture.pages[0].looks_blank());
        assert!(!capture.pages[1].looks_blank());
        assert!(looks_blank(BLANK_INK_FRACTION - 0.001) && !looks_blank(BLANK_INK_FRACTION));
    }

    #[test]
    fn a_card_on_black_is_trimmed_and_judged_as_one_whatever_the_scanner_is_called() {
        let options = CaptureOptions {
            kind: CaptureKind::Card,
            ..CaptureOptions::default()
        };
        let mut sides = vec![png(&card_on_black(true)), png(&card_on_black(false))];
        for side in &mut sides {
            side.delivered_dpi = Some(100);
        }
        let capture = prepare(sides, &options);
        let [face, back] = capture.pages.as_slice() else {
            panic!("two sides");
        };
        for side in [face, back] {
            assert_eq!(side.background, Background::Dark);
            assert!(side.pixel_size[0] < 432 && side.pixel_size[1] < 400, "{:?}", side.pixel_size);
            assert!(side.pixel_size[0] >= 350 && side.pixel_size[1] >= 200, "{:?}", side.pixel_size);
            assert!(side.straighten_suggestion.is_none() && side.rotation_suggestion.is_none());
        }
        assert!(!face.looks_blank(), "a printed face: {}", face.ink_fraction);
        assert!(back.looks_blank(), "a blank back: {}", back.ink_fraction);
    }

    #[test]
    fn one_black_side_makes_every_side_of_a_card_dark_but_not_of_a_document() {
        // A side lying along one whole edge of the frame: that edge is card
        // and the other is backing, so the two edges are not one even colour.
        let flush = DynamicImage::ImageLuma8(GrayImage::from_fn(432, 690, |x, y| {
            Luma([if x < 350 { 178 } else { u8::try_from((x + y) % 7).unwrap() }])
        }));
        assert_ne!(image_ops::frame_backing(&flush), FrameBacking::Dark, "alone it cannot be told");
        let sides = || vec![png(&flush), png(&card_on_black(false))];

        let card = prepare(
            sides(),
            &CaptureOptions {
                kind: CaptureKind::Card,
                ..CaptureOptions::default()
            },
        );
        assert!(card.pages.iter().all(|page| page.background == Background::Dark));

        let document = prepare(sides(), &CaptureOptions::default());
        assert_eq!(document.pages[0].background, Background::Light, "each sheet is its own frame");
        assert_eq!(document.pages[1].background, Background::Dark);
    }

    #[test]
    fn a_scanner_known_to_be_black_backed_is_dark_without_looking() {
        let options = CaptureOptions {
            background: Background::Dark,
            ..CaptureOptions::default()
        };
        // A white page: nothing about it says black.
        let white = DynamicImage::ImageLuma8(GrayImage::from_pixel(300, 300, Luma([245])));
        let capture = prepare(vec![png(&white)], &options);
        assert_eq!(capture.pages[0].background, Background::Dark);
    }

    #[test]
    fn a_gray_page_that_can_be_whitened_says_from_where_and_keeps_its_bytes_unwhitened() {
        // Grainy near-white paper with dark print: the case whitening is for.
        let mut seed = 0x9E37_79B9_u32;
        let page = DynamicImage::ImageLuma8(GrayImage::from_fn(400, 500, |x, y| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let grain = u8::try_from(seed % 9).unwrap();
            Luma([if (60..340).contains(&x) && y % 30 < 6 { 45 } else { 232 + grain }])
        }));
        let options = CaptureOptions {
            trim: false,
            whiten_sigmas: Some(3),
            ..CaptureOptions::default()
        };
        let capture = prepare(vec![png(&page)], &options);
        let prepared = &capture.pages[0];
        assert!(prepared.whiten_threshold.is_some(), "paper this even can be lifted");
        assert!(!prepared.original_thumbnail.is_empty());
        assert_ne!(prepared.thumbnail, prepared.original_thumbnail);
        assert_eq!(stored(prepared), page, "the stored page is as scanned");

        let plain = prepare(vec![png(&page)], &CaptureOptions { trim: false, ..CaptureOptions::default() });
        assert!(plain.pages[0].whiten_threshold.is_none() && plain.pages[0].original_thumbnail.is_empty());
    }

    #[test]
    fn what_was_delivered_is_compared_with_what_was_asked() {
        let at = |dpi: Option<u32>| ScannedPage {
            bytes: Vec::new(),
            content_type: "image/png",
            delivered_dpi: dpi,
        };
        // 11,811 per metre reads back as 300; a hair either way is still 300.
        assert!(same_dpi(300, 300) && same_dpi(299, 300) && same_dpi(305, 300) && !same_dpi(200, 300));
        assert_eq!(delivered_resolution(&[at(Some(300)), at(Some(299))], 300), DeliveredResolution::AsAsked);
        assert_eq!(delivered_resolution(&[at(None), at(None)], 300), DeliveredResolution::AsAsked, "nothing said");
        assert_eq!(delivered_resolution(&[], 300), DeliveredResolution::AsAsked);
        assert_eq!(delivered_resolution(&[at(Some(300)), at(None)], 200), DeliveredResolution::Other(300));
        assert_eq!(delivered_resolution(&[at(Some(200)), at(Some(600))], 200), DeliveredResolution::Mixed(600));
        assert_eq!(delivered_resolution(&[at(Some(300)), at(Some(600))], 200), DeliveredResolution::Mixed(300));
    }

    #[test]
    fn nothing_prints_a_page() {
        let capture = prepare(vec![png(&gray_backed_frame())], &CaptureOptions::default());
        let printed = format!("{capture:?}");
        assert!(printed.contains("pixel_size") && printed.contains("bytes>"), "{printed}");
        assert!(printed.len() < 2_000, "{} characters of debug output", printed.len());
    }
}

#[cfg(all(test, feature = "license"))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod card_tests {
    use image::{
        GrayImage,
        Luma,
    };

    use super::*;
    use crate::license::barcode::fixtures::{
        encode_pdf417,
        synthetic_license,
    };

    /// The face of a generated card, upright: white, with one black block in
    /// its top-left corner to say which way up it is.
    fn card_face() -> DynamicImage {
        DynamicImage::ImageLuma8(GrayImage::from_fn(600, 380, |x, y| {
            Luma([if x < 120 && y < 80 { 0 } else { 245 }])
        }))
    }

    fn card_back() -> DynamicImage {
        encode_pdf417(&synthetic_license())
    }

    fn side(image: &DynamicImage, fed: Orientation) -> ScannedPage {
        ScannedPage {
            bytes: image_ops::encode_png(&image_ops::rotate(image, fed)).unwrap(),
            content_type: "image/png",
            delivered_dpi: Some(300),
        }
    }

    fn card(sides: Vec<ScannedPage>) -> Capture {
        prepare(
            sides,
            &CaptureOptions {
                kind: CaptureKind::Card,
                trim: false,
                read_license: true,
                ..CaptureOptions::default()
            },
        )
    }

    fn stored(page: &PreparedPage) -> DynamicImage {
        image_ops::decode(&page.page.bytes).unwrap()
    }

    fn face_is_upright(image: &DynamicImage) -> bool {
        let gray = image.to_luma8();
        (gray.width(), gray.height()) == (600, 380)
            && gray.get_pixel(20, 20).0[0] < 50
            && gray.get_pixel(580, 360).0[0] > 200
    }

    #[test]
    fn a_card_fed_any_way_round_is_stored_and_pictured_upright() {
        use Orientation::{
            Anticlockwise90,
            Clockwise90,
            UpsideDown,
            Upright,
        };
        // Upside down is upside down for both faces; fed sideways, the two
        // faces are turned opposite ways.
        for (face_fed, back_fed) in [
            (Upright, Upright),
            (UpsideDown, UpsideDown),
            (Clockwise90, Anticlockwise90),
            (Anticlockwise90, Clockwise90),
        ] {
            let capture = card(vec![side(&card_face(), face_fed), side(&card_back(), back_fed)]);
            assert!(capture.license.is_some(), "{face_fed:?}: the barcode reads");
            let [face, back] = capture.pages.as_slice() else {
                panic!("two sides in, two sides out");
            };
            assert!(face_is_upright(&stored(face)), "{face_fed:?}: the face is stored upright");
            assert_eq!(face.pixel_size, [600, 380]);
            assert!(face.thumbnail_size[0] > face.thumbnail_size[1], "{face_fed:?}: and shown upright");
            assert_eq!(
                crate::license::read_license_oriented(&stored(back)).map(|(_, turn)| turn),
                Ok(Upright),
                "{back_fed:?}: the back is stored upright"
            );
            let photo = capture.card_photo.expect("a card with a face has a picture");
            let picture = image_ops::decode(&photo.bytes).unwrap().to_luma8();
            assert_eq!((picture.width(), picture.height()), (photo.width, photo.height));
            assert!(picture.width() > picture.height() && picture.width() <= 600);
            assert!(picture.get_pixel(4, 4).0[0] < 50, "{face_fed:?}: the right way up");
        }
    }

    #[test]
    fn the_picture_is_never_the_barcode_side() {
        use Orientation::{
            UpsideDown,
            Upright,
        };
        let back_first = card(vec![side(&card_back(), UpsideDown), side(&card_face(), UpsideDown)]);
        assert!(back_first.license.is_some());
        let photo = back_first.card_photo.expect("the face is there");
        assert!(image_ops::decode(&photo.bytes).unwrap().to_luma8().get_pixel(4, 4).0[0] < 50);
        assert!(face_is_upright(&stored(&back_first.pages[0])), "and it is put first");

        let back_alone = card(vec![side(&card_back(), Upright)]);
        assert!(back_alone.license.is_some() && back_alone.card_photo.is_none());

        let no_license = card(vec![side(&card_face(), UpsideDown)]);
        assert!(no_license.license.is_none() && no_license.card_photo.is_none());
        assert!(!face_is_upright(&stored(&no_license.pages[0])), "nothing says which way up it is");
    }

    const GRAY: [u8; 3] = [178, 186, 185];

    /// One side of a card as a gray-backed scanner delivers it: the side fed
    /// `fed`, lying `skew` degrees off straight, with backing all round.
    fn on_gray(side_image: &DynamicImage, fed: Orientation, skew: f32) -> ScannedPage {
        let upright = image_ops::rotate(side_image, fed).to_rgb8();
        let (width, height) = (upright.width() + 300, upright.height() + 300);
        let scene = image::RgbImage::from_fn(width, height, |x, y| {
            if (150..width - 150).contains(&x) && (150..height - 150).contains(&y) {
                *upright.get_pixel(x - 150, y - 150)
            } else {
                image::Rgb(GRAY)
            }
        });
        let turned = image_ops::rotate_degrees_colored(&DynamicImage::ImageRgb8(scene), skew, GRAY);
        ScannedPage {
            bytes: image_ops::encode_png(&turned).unwrap(),
            content_type: "image/png",
            delivered_dpi: Some(300),
        }
    }

    fn trimmed_card(sides: Vec<ScannedPage>) -> Capture {
        prepare(
            sides,
            &CaptureOptions {
                kind: CaptureKind::Card,
                read_license: true,
                ..CaptureOptions::default()
            },
        )
    }

    #[test]
    fn a_card_fed_face_down_is_still_delivered_face_first() {
        for fed in [Orientation::Upright, Orientation::UpsideDown] {
            // The back reaches the scanner's first sensor.
            let capture = card(vec![side(&card_back(), fed), side(&card_face(), fed)]);
            assert!(capture.license.is_some());
            let [first, second] = capture.pages.as_slice() else {
                panic!("two sides in, two sides out");
            };
            assert!(face_is_upright(&stored(first)), "{fed:?}: the face is first, and upright");
            assert_eq!(first.pixel_size, [600, 380]);
            assert!(
                crate::license::read_license_oriented(&stored(second)).is_ok(),
                "{fed:?}: the barcode side is second"
            );
            assert!(capture.card_photo.is_some(), "{fed:?}: and the picture is still the face's");
        }
        // One side only, and it is the back: there is nothing to put first.
        let capture = card(vec![side(&card_back(), Orientation::Upright)]);
        assert_eq!(capture.pages.len(), 1);
    }

    #[test]
    fn a_crooked_card_is_straightened_trimmed_and_read() {
        use Orientation::{
            Anticlockwise90,
            Clockwise90,
            UpsideDown,
            Upright,
        };
        let back = card_back();
        for (face_fed, back_fed, skew) in [
            (Upright, Upright, 4.0_f32),
            (Upright, Upright, -6.0),
            (UpsideDown, UpsideDown, 3.0),
            (Clockwise90, Anticlockwise90, -5.0),
            (Anticlockwise90, Clockwise90, 8.0),
        ] {
            let capture = trimmed_card(vec![
                on_gray(&card_face(), face_fed, skew),
                on_gray(&back, back_fed, -skew),
            ]);
            assert!(capture.license.is_some(), "{face_fed:?} at {skew}: the barcode reads");
            let [face, side] = capture.pages.as_slice() else {
                panic!("two sides");
            };
            // Straight, upright, and trimmed to the card: its own size, give
            // or take the resampling.
            let [width, height] = face.pixel_size;
            assert!(width.abs_diff(600) <= 10 && height.abs_diff(380) <= 10, "{face_fed:?} at {skew}: {width}x{height}");
            let [width, height] = side.pixel_size;
            assert!(
                width.abs_diff(back.width()) <= 10 && height.abs_diff(back.height()) <= 10,
                "{back_fed:?} at {skew}: {width}x{height}"
            );
            let stored_face = stored(face).to_luma8();
            assert!(stored_face.get_pixel(30, 30).0[0] < 80, "{face_fed:?} at {skew}: upright");
            assert!(capture.card_photo.is_some());
        }
    }

    #[test]
    fn straightening_can_be_switched_off() {
        let capture = prepare(
            vec![on_gray(&card_face(), Orientation::Upright, 6.0)],
            &CaptureOptions {
                kind: CaptureKind::Card,
                straighten_cards: false,
                ..CaptureOptions::default()
            },
        );
        let [width, height] = capture.pages[0].pixel_size;
        // Wider and taller than the 600 x 380 card: the box round it at 6 degrees.
        assert!(width > 620 && height > 420, "the box around a crooked card: {width}x{height}");
    }

    #[test]
    fn backing_left_at_the_edges_of_a_crooked_blank_sheet_is_not_print() {
        // A blank sheet about a degree crooked in its box: wedges of gray
        // backing down the sides, and a thin strip along the bottom.
        let blank = DynamicImage::ImageRgb8(image::RgbImage::from_fn(1800, 2700, |x, y| {
            let wedge = y / 60;
            let backing = x < wedge || x >= 1800 - (45 - wedge.min(45)) || y >= 2690;
            image::Rgb(if backing { GRAY } else { [250, 250, 244] })
        }));
        // Next to nothing: a few samples where two strips meet in a corner.
        let share = ink_fraction(&blank, Background::Light);
        assert!(share < 0.001, "{share}");

        // The same sheet with one line of print is not blank for it...
        let mut printed = blank.to_rgb8();
        for y in 400..412 {
            for x in 300..1500 {
                printed.put_pixel(x, y, image::Rgb([20, 20, 20]));
            }
        }
        let one_line = ink_fraction(&DynamicImage::ImageRgb8(printed), Background::Light);
        assert!(one_line > 0.002 && one_line < 0.02, "{one_line}");

        // ...and print that reaches the edge is still print: a run too long
        // to be backing is not skipped.
        let banner = DynamicImage::ImageRgb8(image::RgbImage::from_fn(1000, 1000, |x, _| {
            image::Rgb(if x < 300 { [10, 10, 10] } else { [250; 3] })
        }));
        let share = ink_fraction(&banner, Background::Light);
        assert!((share - 0.3).abs() < 0.01, "{share}");
    }

    #[test]
    fn a_document_is_never_read_for_a_license() {
        let capture = prepare(
            vec![side(&card_back(), Orientation::Upright)],
            &CaptureOptions {
                trim: false,
                read_license: true,
                ..CaptureOptions::default()
            },
        );
        assert!(capture.license.is_none());
    }
}
