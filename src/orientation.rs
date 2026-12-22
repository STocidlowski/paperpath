//! Which way up a page's text reads: the scan editor's advisory "Rotate?"
//! (corpus study D2, 2026-10-03).
//!
//! Pages arrive upside down (a Brother feeder's page 24) or sideways (a
//! landscape table on a portrait sheet, page 08), and nothing told the
//! operator. This measures, on the page **as captured**, whether its text
//! lines run across or down the page and which way up they read, and
//! suggests the quarter turn that makes it upright. It never turns anything:
//! the editor offers the suggestion, exactly as it offers Straighten, and the
//! operator accepts it.
//!
//! ## The two measurements
//!
//! The page is cropped to its ink, shrunk to a working copy at most
//! [`WORKING_LONG_EDGE`] pixels long, thresholded (Otsu), and stripped of
//! ruling lines (any ink run [`RULE_RUN`] pixels or longer, across or down),
//! which belong to forms rather than to text. Then, cut into strips
//! [`STRIP`] pixels wide so a feeder skew of a degree or two does not smear
//! one line into the next:
//!
//! * **Which axis the lines run along.** Between text lines lie rows with no ink at all; between
//!   characters, almost never a whole column. So the share of empty rows inside each strip's inked
//!   span (the *gap fraction*) is high across the lines and low along them. Measured both ways; the
//!   larger by [`AXIS_RATIO`] wins, or nothing is suggested.
//! * **Which way up.** Each strip's row profile is split into line segments. A Latin line has a
//!   dense core (the x-height) with sparse ink above it (ascenders and capitals: b d f h k l t,
//!   every capital and digit) and sparser ink below (descenders: g j p q y). So, summed over the
//!   page, the ink above the cores outweighs the ink below when the page is upright, and the
//!   reverse when it is upside down. The *polarity* `(above - below) / (above + below)` must clear
//!   [`POLARITY_GATE`].
//!
//! ## What is not text
//!
//! The first version offered "rotate 180°?" on every upright **all-caps**
//! page (polarity -0.18 to -0.87 in eight fonts) and "90°?" on upright
//! **numeric tables**; the real-scan corpus had neither. Two rules fixed it:
//!
//! * **Only x-height-shaped segments vote.** A segment counts toward the polarity only when its
//!   core is at most [`MAX_CORE_SHARE`] of its height, that is, when it has an x-height core with
//!   an ascender or descender zone beside it. An all-caps or digit line is nearly all core, so it
//!   votes on nothing; a mixed-case line has a core of about half its height.
//! * **Lines are spaced like lines.** The median gap between consecutive line segments in a strip
//!   must be at least [`MIN_LEADING`] of the median segment height. Text has leading near a line's
//!   height; a table's columns seen sideways break into digit-sized pieces a pixel or two apart
//!   (measured 0.11-0.60 against 0.82 and up for text). Without it, a table turned on its side read
//!   as upside-down text and an upright table as sideways text.
//!
//! Measured on the redacted corpus (`tests/orientation_measurement.rs`): the
//! 389 upright page images, including all 112 handouts, give no suggestion;
//! the four upside-down and five sideways pages are found, each the right
//! way; the two rotated EKG strips are missed (an EKG has no text lines to
//! speak of). Precision 9/9, recall 9/11. On rendered pages
//! (`tests/orientation_fixtures.rs`): no suggestion on any upright all-caps
//! page or table, no wrong turn on turned ones, every mixed-case control
//! found. The constants below give each gate's margins.
//!
//! Everything here is non-generic and `image`-only (quirk 8: it runs on the
//! scanner worker and must be compiled at this crate's opt-level).

use image::{
    DynamicImage,
    GrayImage,
};

use crate::image_ops::Orientation;

/// The longest edge, in pixels, of the working copy. About 145 dpi on a
/// Letter page: an x-height of about ten pixels, enough to see ascenders.
pub const WORKING_LONG_EDGE: u32 = 1_600;

/// Strip width in working pixels. A one-degree skew moves a line about one
/// pixel across a strip.
const STRIP: usize = 64;

/// An ink run this long, across or down, is a ruling line, not text.
const RULE_RUN: usize = 60;

/// A line segment's height must lie in this range, in working pixels.
const SEGMENT_HEIGHTS: std::ops::RangeInclusive<usize> = 6..=50;

/// A line segment needs at least this much ink to count (half a strip).
const SEGMENT_MIN_INK: u32 = 32;

/// Pixels at or darker than this bound the inked area the page is cropped to.
const CROP_DARK: u8 = 160;

/// A row or column needs more than this many dark pixels to bound the crop.
const CROP_MIN_DARK: u32 = 2;

/// The Otsu threshold is never taken above this level: paper is lighter.
const MAX_INK_THRESHOLD: u8 = 200;

/// The text axis wins only when its gap fraction is this many times the
/// other's. On the corpus, upright pages measure 1.12 or more across and
/// never more than 0.89 down; the upside-down pages 1.49 or more across; the
/// sideways pages 2.29 or more down.
pub const AXIS_RATIO: f32 = 1.3;

/// The text axis needs at least this gap fraction: a page of real lines has
/// about 0.5 or more; an EKG strip about 0.17.
pub const MIN_GAP_FRACTION: f32 = 0.35;

/// The polarity a suggestion needs, over x-height-shaped segments only. On
/// the corpus, upright pages clearing every other gate measure no lower than
/// -0.04; the upside-down pages -0.28 to -0.41; the sideways pages +0.48 to
/// +0.56 once turned. The gate leans to missing a turned page rather than
/// turning an upright one.
pub const POLARITY_GATE: f32 = 0.18;

/// A suggestion needs at least this many x-height-shaped line segments on
/// its axis: the polarity of a few lines is noise. An upright page holding
/// only a header and a signature line once measured -0.19 on 63 segments of
/// any shape; all-caps pages reach at most 57 shaped segments; the turned
/// corpus pages have 102 or more.
pub const MIN_SEGMENTS: u32 = 100;

/// A segment votes on the way up only when its core is at most this share of
/// its height: a mixed-case line's x-height core is about half its
/// height (two-thirds with only ascenders), an all-caps or digit line's nearly
/// all of it.
pub const MAX_CORE_SHARE: f64 = 0.75;

/// The axis that decides needs a median gap between its line segments of at
/// least this share of their median height. Text measures 0.82 and
/// up (real scans 1.24 and up); numeric tables seen along their columns 0.11
/// to 0.60.
pub const MIN_LEADING: f32 = 0.7;

/// What one axis of the page measured.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AxisEvidence {
    /// Share of empty rows inside each strip's inked span, read across the
    /// lines this axis assumes.
    pub gap_fraction: f32,
    /// `(above - below) / (above + below)` over every line segment, where
    /// "above" is toward the top of the page turned so this axis reads
    /// across.
    pub polarity: f32,
    /// Line segments with an x-height core, which are the ones that vote.
    pub segments: u32,
    /// Median gap between consecutive line segments in a strip over their
    /// median height; `0.0` with fewer than two.
    pub leading: f32,
}

/// The orientation measurement of one page.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OrientationEstimate {
    /// Lines read across the page as captured.
    pub across: AxisEvidence,
    /// Lines read down the page, measured on the page turned a quarter
    /// clockwise.
    pub down: AxisEvidence,
}

impl OrientationEstimate {
    /// The quarter turn that would make the text read upright, when the
    /// evidence clears every gate; `None` for an upright page and for any page
    /// the measurement cannot vouch for (a photograph, a blank, a chart).
    #[must_use]
    pub fn suggestion(self) -> Option<Orientation> {
        let (across, down) = (self.across, self.down);
        let decisive = |axis: AxisEvidence, other: AxisEvidence| {
            axis.gap_fraction >= MIN_GAP_FRACTION
                && axis.gap_fraction >= other.gap_fraction * AXIS_RATIO
                && axis.segments >= MIN_SEGMENTS
                && axis.leading >= MIN_LEADING
        };
        if decisive(across, down) {
            return (across.polarity <= -POLARITY_GATE).then_some(Orientation::UpsideDown);
        }
        if decisive(down, across) {
            if down.polarity >= POLARITY_GATE {
                return Some(Orientation::Clockwise90);
            }
            if down.polarity <= -POLARITY_GATE {
                return Some(Orientation::Anticlockwise90);
            }
        }
        None
    }
}

/// A row-major ink mask: `true` is ink.
struct Ink {
    width: usize,
    height: usize,
    cells: Vec<bool>,
}

impl Ink {
    fn at(&self, x: usize, y: usize) -> bool {
        y.checked_mul(self.width)
            .and_then(|row| row.checked_add(x))
            .and_then(|index| self.cells.get(index))
            .copied()
            .unwrap_or(false)
    }

    /// The same mask turned a quarter clockwise: row `r` of the result is
    /// column `r` of this one, read from the bottom up.
    fn turned_clockwise(&self) -> Self {
        let (width, height) = (self.height, self.width);
        let mut cells = Vec::with_capacity(self.cells.len());
        for row in 0..height {
            for column in 0..width {
                let source_row = self.height.saturating_sub(1).saturating_sub(column);
                cells.push(self.at(row, source_row));
            }
        }
        Self { width, height, cells }
    }

    /// Ink per row within columns `left..right`.
    fn row_profile(&self, left: usize, right: usize) -> Vec<u32> {
        (0..self.height)
            .map(|y| {
                let start = y.saturating_mul(self.width);
                let cells = self
                    .cells
                    .get(start.saturating_add(left)..start.saturating_add(right.min(self.width)))
                    .unwrap_or(&[]);
                u32::try_from(cells.iter().filter(|cell| **cell).count()).unwrap_or(u32::MAX)
            })
            .collect()
    }

    /// The strips' column ranges: [`STRIP`] wide from the left, stopping
    /// before a final strip narrower than half of one.
    fn strips(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        let last_start = self.width.saturating_sub(STRIP / 2);
        (0..last_start)
            .step_by(STRIP)
            .map(|left| (left, left.saturating_add(STRIP).min(self.width)))
    }
}

/// Measure which way up `image`'s text reads. Cheap: one pass over the page
/// to crop it, the rest on a working copy of at most
/// [`WORKING_LONG_EDGE`] pixels.
#[must_use]
pub fn estimate_orientation(image: &DynamicImage) -> OrientationEstimate {
    let gray = image.to_luma8();
    let Some(cropped) = crop_to_ink(&gray) else {
        return OrientationEstimate::default();
    };
    let working = shrink(&cropped);
    let threshold = otsu(&working).min(MAX_INK_THRESHOLD);
    let ink = without_rules(&Ink {
        width: usize::try_from(working.width()).unwrap_or(0),
        height: usize::try_from(working.height()).unwrap_or(0),
        cells: working.as_raw().iter().map(|level| *level <= threshold).collect(),
    });
    let turned = ink.turned_clockwise();
    OrientationEstimate {
        across: measure(&ink),
        down: measure(&turned),
    }
}

/// `gray` cropped to the rows and columns holding more than
/// [`CROP_MIN_DARK`] pixels at or below [`CROP_DARK`]; `None` for a page
/// with too little ink to bound.
fn crop_to_ink(gray: &GrayImage) -> Option<GrayImage> {
    let width = usize::try_from(gray.width()).ok()?;
    if width == 0 {
        return None;
    }
    let mut rows = Vec::with_capacity(usize::try_from(gray.height()).unwrap_or(0));
    let mut columns = vec![0_u32; width];
    for row in gray.as_raw().chunks_exact(width) {
        let mut dark = 0_u32;
        for (column, level) in columns.iter_mut().zip(row) {
            if *level < CROP_DARK {
                dark = dark.saturating_add(1);
                *column = column.saturating_add(1);
            }
        }
        rows.push(dark);
    }
    let bounds = |counts: &[u32]| {
        let first = counts.iter().position(|count| *count > CROP_MIN_DARK)?;
        let last = counts.iter().rposition(|count| *count > CROP_MIN_DARK)?;
        (last > first).then_some((first, last))
    };
    let (top, bottom) = bounds(&rows)?;
    let (left, right) = bounds(&columns)?;
    let span = |first: usize, last: usize| u32::try_from(last.saturating_sub(first).saturating_add(1)).ok();
    Some(
        image::imageops::crop_imm(
            gray,
            u32::try_from(left).ok()?,
            u32::try_from(top).ok()?,
            span(left, right)?,
            span(top, bottom)?,
        )
        .to_image(),
    )
}

/// `gray` shrunk so its long edge is at most [`WORKING_LONG_EDGE`]; never
/// enlarged. Area sampling (`thumbnail`), which on the corpus measured 137 ms
/// a page for the whole estimate against 373 ms with a triangle filter, and
/// the same suggestions.
fn shrink(gray: &GrayImage) -> GrayImage {
    let (width, height) = (gray.width(), gray.height());
    let long = width.max(height);
    if long <= WORKING_LONG_EDGE {
        return gray.clone();
    }
    let scale = |edge: u32| {
        let scaled = u64::from(edge)
            .saturating_mul(u64::from(WORKING_LONG_EDGE))
            .saturating_add(u64::from(long) / 2)
            .checked_div(u64::from(long))
            .unwrap_or(1);
        u32::try_from(scaled).unwrap_or(1).max(1)
    };
    image::imageops::thumbnail(gray, scale(width), scale(height))
}

/// Otsu's threshold: the level that best separates ink from paper. Pixels
/// at or below it are ink (the darker class includes the level itself).
fn otsu(gray: &GrayImage) -> u8 {
    let mut histogram = [0_u32; 256];
    for level in gray.as_raw() {
        if let Some(count) = histogram.get_mut(usize::from(*level)) {
            *count = count.saturating_add(1);
        }
    }
    let total: f64 = histogram.iter().map(|count| f64::from(*count)).sum();
    let weighted_total: f64 = histogram
        .iter()
        .zip(0_u8..=u8::MAX)
        .map(|(count, level)| f64::from(*count) * f64::from(level))
        .sum();
    let (mut background, mut background_sum) = (0.0_f64, 0.0_f64);
    let (mut best, mut threshold) = (0.0_f64, 128_u8);
    for (count, level) in histogram.iter().zip(0_u8..=u8::MAX) {
        background += f64::from(*count);
        if background <= 0.0 {
            continue;
        }
        let foreground = total - background;
        if foreground <= 0.0 {
            break;
        }
        background_sum = f64::from(*count).mul_add(f64::from(level), background_sum);
        let background_mean = background_sum / background;
        let foreground_mean = (weighted_total - background_sum) / foreground;
        let between = background * foreground * (background_mean - foreground_mean).powi(2);
        if between > best {
            best = between;
            threshold = level;
        }
    }
    threshold
}

/// `ink` without ruling lines: every pixel in a run of [`RULE_RUN`] or more,
/// across or down, judged on the mask as given.
fn without_rules(ink: &Ink) -> Ink {
    let mut rule = vec![false; ink.cells.len()];
    let mut mark = |indices: &mut dyn Iterator<Item = usize>| {
        let mut run: Vec<usize> = Vec::new();
        let mut flush = |run: &mut Vec<usize>| {
            if run.len() >= RULE_RUN {
                for index in run.iter() {
                    if let Some(cell) = rule.get_mut(*index) {
                        *cell = true;
                    }
                }
            }
            run.clear();
        };
        for index in indices {
            if ink.cells.get(index).copied().unwrap_or(false) {
                run.push(index);
            } else {
                flush(&mut run);
            }
        }
        flush(&mut run);
    };
    for y in 0..ink.height {
        let start = y.saturating_mul(ink.width);
        mark(&mut (start..start.saturating_add(ink.width)));
    }
    for x in 0..ink.width {
        mark(&mut (0..ink.height).map(|y| y.saturating_mul(ink.width).saturating_add(x)));
    }
    Ink {
        width: ink.width,
        height: ink.height,
        cells: ink
            .cells
            .iter()
            .zip(&rule)
            .map(|(cell, rule)| *cell && !*rule)
            .collect(),
    }
}

/// The gap fraction and polarity of `ink`, reading its rows as text lines.
fn measure(ink: &Ink) -> AxisEvidence {
    let (mut gaps, mut spanned) = (0_u32, 0_u32);
    let (mut above, mut below, mut segments) = (0_u32, 0_u32, 0_u32);
    // Every line-shaped segment's height, and the gap from each to the next
    // one in its strip, for the leading.
    let (mut heights, mut leads) = (Vec::new(), Vec::new());
    for (left, right) in ink.strips() {
        let profile = ink.row_profile(left, right);
        if let (Some(first), Some(last)) = (
            profile.iter().position(|ink| *ink > 0),
            profile.iter().rposition(|ink| *ink > 0),
        ) && last > first
        {
            let span = profile.get(first..=last).unwrap_or(&[]);
            gaps = gaps.saturating_add(u32::try_from(span.iter().filter(|ink| **ink == 0).count()).unwrap_or(0));
            spanned = spanned.saturating_add(u32::try_from(span.len()).unwrap_or(0));
        }
        let mut previous_end: Option<usize> = None;
        for (start, segment) in runs(&profile) {
            let Some(shape) = split_at_core(segment) else {
                continue;
            };
            heights.push(segment.len());
            if let Some(end) = previous_end {
                leads.push(start.saturating_sub(end));
            }
            previous_end = Some(start.saturating_add(segment.len()));
            if shape.x_height {
                above = above.saturating_add(shape.above);
                below = below.saturating_add(shape.below);
                segments = segments.saturating_add(1);
            }
        }
    }
    let leading = match (median(&mut leads), median(&mut heights)) {
        (Some(gap), Some(height)) if height > 0.0 => f64_to_f32(gap / height),
        _ => 0.0,
    };
    let ratio = |part: u32, whole: u32| {
        if whole == 0 {
            0.0
        } else {
            f64_to_f32(f64::from(part) / f64::from(whole))
        }
    };
    let polarity = if above.saturating_add(below) == 0 {
        0.0
    } else {
        f64_to_f32((f64::from(above) - f64::from(below)) / (f64::from(above) + f64::from(below)))
    };
    AxisEvidence {
        gap_fraction: ratio(gaps, spanned),
        polarity,
        segments,
        leading,
    }
}

/// The non-empty runs of `profile`, each with the row it starts at.
fn runs(profile: &[u32]) -> Vec<(usize, &[u32])> {
    let mut found = Vec::new();
    let mut start = None;
    for (row, ink) in profile.iter().enumerate() {
        match (start, *ink > 0) {
            (None, true) => start = Some(row),
            (Some(first), false) => {
                found.push((first, profile.get(first..row).unwrap_or(&[])));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(first) = start {
        found.push((first, profile.get(first..).unwrap_or(&[])));
    }
    found
}

/// The median of `values` (the mean of the middle two for an even count);
/// `None` when empty. Sorts in place.
fn median(values: &mut [usize]) -> Option<f64> {
    values.sort_unstable();
    let middle = values.len() / 2;
    let upper = u32::try_from(*values.get(middle)?).ok()?;
    if values.len() % 2 == 1 {
        return Some(f64::from(upper));
    }
    let lower = u32::try_from(*values.get(middle.checked_sub(1)?)?).ok()?;
    Some(f64::midpoint(f64::from(lower), f64::from(upper)))
}

/// What one line segment measured.
struct SegmentShape {
    /// Ink above the core.
    above: u32,
    /// Ink below the core.
    below: u32,
    /// The core is at most [`MAX_CORE_SHARE`] of the segment's height: an
    /// x-height with an ascender or descender zone beside it.
    x_height: bool,
}

/// One line segment's ink above and below its core, and whether the core is
/// an x-height, or `None` when it is not line-shaped (too short, too tall, too
/// faint). The core is every row carrying at least half the segment's
/// 90th-percentile row, from the first such row to the last.
fn split_at_core(segment: &[u32]) -> Option<SegmentShape> {
    if !SEGMENT_HEIGHTS.contains(&segment.len()) {
        return None;
    }
    let total = segment.iter().fold(0_u32, |sum, ink| sum.saturating_add(*ink));
    if total < SEGMENT_MIN_INK {
        return None;
    }
    let mut sorted = segment.to_vec();
    sorted.sort_unstable();
    // The 90th percentile, interpolated between neighbours as numpy does.
    let tenths = sorted.len().saturating_sub(1).saturating_mul(9);
    let lower = sorted.get(tenths / 10).copied().unwrap_or(0);
    let upper = sorted.get((tenths / 10).saturating_add(1)).copied().unwrap_or(lower);
    let fraction = f64::from(u32::try_from(tenths % 10).unwrap_or(0)) / 10.0;
    let percentile = (f64::from(upper) - f64::from(lower)).mul_add(fraction, f64::from(lower));
    let core = |ink: &u32| f64::from(*ink) >= 0.5 * percentile;
    let top = segment.iter().position(core)?;
    let bottom = segment.iter().rposition(core)?;
    let sum = |rows: &[u32]| rows.iter().fold(0_u32, |sum, ink| sum.saturating_add(*ink));
    let rows = |count: usize| f64::from(u32::try_from(count).unwrap_or(u32::MAX));
    Some(SegmentShape {
        above: sum(segment.get(..top).unwrap_or(&[])),
        below: sum(segment.get(bottom.saturating_add(1)..).unwrap_or(&[])),
        x_height: rows(bottom.saturating_sub(top).saturating_add(1)) <= MAX_CORE_SHARE * rows(segment.len()),
    })
}

/// `value` as `f32`, saturating; the ratios here are within -1..=1.
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "f64 to f32 has no checked form in std; the values are ratios in -1..=1"
)]
const fn f64_to_f32(value: f64) -> f32 {
    value as f32
}

#[cfg(test)]
mod tests {
    use image::{
        GrayImage,
        Luma,
    };

    use super::*;
    use crate::image_ops::rotate;

    /// A deterministic stream of small numbers, so the synthetic text has no
    /// columns that line up from one line to the next.
    struct Lcg(u32);

    impl Lcg {
        fn draw(&mut self, below: u32) -> u32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (self.0 >> 16).checked_rem(below).unwrap_or(0)
        }
    }

    /// An upright page of synthetic Latin text: lines of "words" whose
    /// glyphs are x-height blocks, a third of them with an ascender above
    /// and a tenth with a descender below, left-aligned and ragged right, at
    /// about one-and-a-half line spacing.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "fixture geometry: small constants on a 1100 x 1400 page"
    )]
    fn text_page() -> DynamicImage {
        let (width, height) = (1_100_u32, 1_400_u32);
        let mut page = GrayImage::from_pixel(width, height, Luma([255]));
        let mut random = Lcg(7);
        let fill = |page: &mut GrayImage, x0: u32, y0: u32, x1: u32, y1: u32| {
            for y in y0..y1.min(height) {
                for x in x0..x1.min(width) {
                    page.put_pixel(x, y, Luma([25]));
                }
            }
        };
        for line in 0..30_u32 {
            let top = 80 + line * 42;
            let right = 600 + random.draw(400);
            let mut x = 80;
            while x < right {
                let glyphs = 2 + random.draw(6);
                for _ in 0..glyphs {
                    let glyph = 4 + random.draw(4);
                    fill(&mut page, x, top + 8, x + glyph, top + 18);
                    match random.draw(10) {
                        0..=2 => fill(&mut page, x, top + 2, x + 2, top + 8),
                        3 => fill(&mut page, x + glyph - 2, top + 18, x + glyph, top + 23),
                        _ => {}
                    }
                    x += glyph + 1 + random.draw(2);
                }
                x += 6 + random.draw(5);
            }
        }
        DynamicImage::ImageLuma8(page)
    }

    /// Synthetic glyph rows that are not mixed-case text: `caps` lines are
    /// cap-height blocks with an occasional comma below the baseline;
    /// otherwise right-aligned columns of digit blocks with decimal commas,
    /// a numeric table.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "fixture geometry: small constants on a 1100 x 1400 page"
    )]
    fn not_text_page(caps: bool) -> DynamicImage {
        let (width, height) = (1_100_u32, 1_400_u32);
        let mut page = GrayImage::from_pixel(width, height, Luma([255]));
        let mut random = Lcg(23);
        let fill = |page: &mut GrayImage, x0: u32, y0: u32, x1: u32, y1: u32| {
            for y in y0..y1.min(height) {
                for x in x0..x1.min(width) {
                    page.put_pixel(x, y, Luma([25]));
                }
            }
        };
        if caps {
            for line in 0..30_u32 {
                let top = 80 + line * 42;
                let right = 600 + random.draw(400);
                let mut x = 80;
                while x < right {
                    for _ in 0..2 + random.draw(6) {
                        let glyph = 5 + random.draw(4);
                        fill(&mut page, x, top, x + glyph, top + 14);
                        x += glyph + 2;
                    }
                    if random.draw(3) == 0 {
                        fill(&mut page, x, top + 12, x + 2, top + 18);
                    }
                    x += 9 + random.draw(5);
                }
            }
        } else {
            for row in 0..60_u32 {
                let top = 80 + row * 20;
                for column in 0..4_u32 {
                    let mut x = 300 + column * 230;
                    for digit in 0..4 + random.draw(4) {
                        x -= 9;
                        fill(&mut page, x, top, x + 7, top + 12);
                        if digit == 2 {
                            x -= 4;
                            fill(&mut page, x, top + 10, x + 2, top + 15);
                        }
                    }
                }
            }
        }
        DynamicImage::ImageLuma8(page)
    }

    #[test]
    fn all_caps_and_numeric_tables_are_never_offered_a_wrong_turn() {
        // an all-caps page read as upside down and an upright table
        // as sideways. Upright, neither may be offered anything; turned, a
        // miss is fine but never the wrong turn.
        for caps in [true, false] {
            let page = not_text_page(caps);
            for (captured, undo) in [
                (Orientation::Upright, Orientation::Upright),
                (Orientation::UpsideDown, Orientation::UpsideDown),
                (Orientation::Clockwise90, Orientation::Anticlockwise90),
                (Orientation::Anticlockwise90, Orientation::Clockwise90),
            ] {
                let estimate = estimate_orientation(&rotate(&page, captured));
                let offered = estimate.suggestion();
                assert!(
                    offered.is_none() || (captured != Orientation::Upright && offered == Some(undo)),
                    "caps {caps}, captured {captured:?}: offered {offered:?}, {estimate:?}"
                );
            }
        }
    }

    #[test]
    fn upright_synthetic_text_gets_no_suggestion() {
        let estimate = estimate_orientation(&text_page());
        assert_eq!(estimate.suggestion(), None, "{estimate:?}");
        assert!(estimate.across.polarity > POLARITY_GATE, "{estimate:?}");
        assert!(
            estimate.across.gap_fraction > estimate.down.gap_fraction * AXIS_RATIO,
            "{estimate:?}"
        );
    }

    #[test]
    fn each_quarter_turn_is_suggested_back_to_upright() {
        // The page as captured is the upright page turned by `captured`; the
        // suggestion is the turn that undoes it.
        for (captured, undo) in [
            (Orientation::UpsideDown, Orientation::UpsideDown),
            (Orientation::Clockwise90, Orientation::Anticlockwise90),
            (Orientation::Anticlockwise90, Orientation::Clockwise90),
        ] {
            let page = rotate(&text_page(), captured);
            let estimate = estimate_orientation(&page);
            assert_eq!(estimate.suggestion(), Some(undo), "captured {captured:?}: {estimate:?}");
            // And the suggestion, applied, reads upright.
            let fixed = rotate(&page, undo);
            assert_eq!(estimate_orientation(&fixed).suggestion(), None, "{captured:?}");
        }
    }

    #[test]
    fn a_skewed_page_still_reads_the_right_way() {
        for skew in [-3.0_f32, 2.0] {
            let page = crate::image_ops::apply_deskew(&rotate(&text_page(), Orientation::UpsideDown), skew);
            assert_eq!(
                estimate_orientation(&page).suggestion(),
                Some(Orientation::UpsideDown),
                "{skew}"
            );
            let upright = crate::image_ops::apply_deskew(&text_page(), skew);
            assert_eq!(estimate_orientation(&upright).suggestion(), None, "{skew}");
        }
    }

    #[test]
    fn blank_and_photo_like_pages_get_no_suggestion() {
        let blank = DynamicImage::ImageLuma8(GrayImage::from_pixel(850, 1100, Luma([250])));
        assert_eq!(estimate_orientation(&blank), OrientationEstimate::default());
        assert_eq!(estimate_orientation(&blank).suggestion(), None);

        // Smooth shading with grain: no lines in either direction.
        let mut random = Lcg(11);
        let photo = GrayImage::from_fn(900, 1200, |x, y| {
            let shade = (x * 3 + y * 2) % 256;
            Luma([u8::try_from((shade + random.draw(40)) % 256).unwrap()])
        });
        for turn in [Orientation::Upright, Orientation::Clockwise90] {
            let estimate = estimate_orientation(&rotate(&DynamicImage::ImageLuma8(photo.clone()), turn));
            assert_eq!(estimate.suggestion(), None, "{estimate:?}");
        }

        // A black block (the fake document page): ink, but no lines.
        let mut block = GrayImage::from_pixel(850, 1100, Luma([255]));
        for y in 366..733 {
            for x in 283..566 {
                block.put_pixel(x, y, Luma([0]));
            }
        }
        assert_eq!(
            estimate_orientation(&DynamicImage::ImageLuma8(block)).suggestion(),
            None
        );
    }

    #[test]
    fn ruling_lines_do_not_count_as_text() {
        // A grid of long rules only: removed before measuring.
        let mut grid = GrayImage::from_pixel(1000, 1300, Luma([255]));
        for y in (100..1200).step_by(40) {
            for x in 100..900 {
                grid.put_pixel(x, y, Luma([0]));
            }
        }
        for x in (100..900).step_by(120) {
            for y in 100..1200 {
                grid.put_pixel(x, y, Luma([0]));
            }
        }
        let estimate = estimate_orientation(&DynamicImage::ImageLuma8(grid));
        assert_eq!(estimate.across.segments, 0, "{estimate:?}");
        assert_eq!(estimate.suggestion(), None);
    }

    #[test]
    fn the_gates_each_hold_a_suggestion_back() {
        let strong = AxisEvidence {
            gap_fraction: 0.7,
            polarity: -0.3,
            segments: 400,
            leading: 1.2,
        };
        let weak_axis = AxisEvidence {
            gap_fraction: 0.3,
            polarity: 0.0,
            segments: 400,
            leading: 1.2,
        };
        let page = OrientationEstimate {
            across: strong,
            down: weak_axis,
        };
        assert_eq!(page.suggestion(), Some(Orientation::UpsideDown));
        let mild = OrientationEstimate {
            across: AxisEvidence {
                polarity: -0.17,
                ..strong
            },
            ..page
        };
        assert_eq!(mild.suggestion(), None, "polarity under the gate");
        let ambiguous = OrientationEstimate {
            down: AxisEvidence {
                gap_fraction: 0.6,
                ..weak_axis
            },
            ..page
        };
        assert_eq!(ambiguous.suggestion(), None, "neither axis wins by the ratio");
        let sparse = OrientationEstimate {
            across: AxisEvidence { segments: 99, ..strong },
            ..page
        };
        assert_eq!(sparse.suggestion(), None, "too few x-height lines");
        let packed = OrientationEstimate {
            across: AxisEvidence { leading: 0.6, ..strong },
            ..page
        };
        assert_eq!(packed.suggestion(), None, "pieces packed tighter than lines");
        let packed_sideways = OrientationEstimate {
            across: weak_axis,
            down: AxisEvidence { leading: 0.6, ..strong },
        };
        assert_eq!(packed_sideways.suggestion(), None, "a table's columns, seen sideways");
        let faint = OrientationEstimate {
            across: AxisEvidence {
                gap_fraction: 0.34,
                ..strong
            },
            down: AxisEvidence {
                gap_fraction: 0.1,
                ..weak_axis
            },
        };
        assert_eq!(faint.suggestion(), None, "no line structure");
        let sideways = OrientationEstimate {
            across: weak_axis,
            down: AxisEvidence {
                polarity: 0.3,
                ..strong
            },
        };
        assert_eq!(sideways.suggestion(), Some(Orientation::Clockwise90));
        let other_way = OrientationEstimate {
            across: weak_axis,
            down: strong,
        };
        assert_eq!(other_way.suggestion(), Some(Orientation::Anticlockwise90));
    }
}
