//! Lift a gray page's paper to white.
//!
//! A gray scan is noisy near-white paper, and the noise is most of the file:
//! a 6 MB PNG page is about 2 MB once the paper is white, and stays lossless.
//! [`whiten_threshold`] measures a page's paper level and decides whether it
//! can be lifted; [`apply_whiten`] lifts it. Photographs and colour captures
//! are left alone.

use image::{
    DynamicImage,
    GrayImage,
    Luma,
};

// --- Background whitening ---------------------------------
//
// A gray scan is noisy near-white paper, and the noise is most of the file:
// a 6 MB PNG page is 2 MB once the paper is white, and then stays lossless
// PNG. The standard is "readable, renderable, not bit-perfection"; photographs keep their fidelity, which is why only gray document captures
// are ever whitened. Measured on a corpus of scanned office pages.

/// How far below the whitening threshold the soft ramp starts: levels from
/// here up to the threshold are stretched towards white rather than cut, so a
/// stroke keeps its anti-aliased edge.
pub const WHITEN_RAMP_WIDTH: u8 = 40;

/// The lowest threshold whitening will use. With the ramp below it, nothing
/// at or under 128, the stroke level, is ever touched.
pub const WHITEN_MIN_THRESHOLD: u8 = 168;

/// The furthest below the paper level whitening ever starts, whatever the
/// grain and the strength (review: faded fax text 40 levels under its paper
/// lost half its pixels at Strong).
pub const WHITEN_MAX_DEPTH: u8 = 40;

/// The darkest paper whitening treats as paper. A page whose lightest common
/// level is darker than this is a photograph, a dark form or a bad scan, and
/// is left alone.
const WHITEN_PAPER_FLOOR: u8 = 180;

/// How far below the paper level the grain is sampled, to estimate its width
/// without counting text edges.
const WHITEN_GRAIN_WINDOW: u8 = 30;

/// How many pixels sit at each gray level.
fn luma_histogram(gray: &GrayImage) -> [u64; 256] {
    let mut histogram = [0_u64; 256];
    for pixel in gray.pixels() {
        let Luma([level]) = *pixel;
        if let Some(count) = histogram.get_mut(usize::from(level)) {
            *count = count.saturating_add(1);
        }
    }
    histogram
}

/// How far either side a smoothed histogram bin must beat its neighbours to
/// count as a peak.
const PEAK_REACH: u8 = 8;

/// A peak counts as paper only if its smoothed height is at least this share
/// (in quarters) of the tallest peak in the light half.
const PEAK_SHARE_QUARTERS: u64 = 1;

/// Paper at or above this level is clipped by the scanner, so it has no light
/// side to measure its grain on.
const CLIPPED_PAPER: u8 = 248;

/// The most grain a page is credited with. Measured scanner paper is 4-6
/// levels; anything wider is content, not grain.
const WHITEN_MAX_GRAIN: u8 = 12;

/// The paper level and its grain width.
///
/// **The paper level** is the **brightest dominant peak** of the light half of
/// the histogram: the brightest level whose 5-bin smoothed count
/// is a local maximum within [`PEAK_REACH`] levels and at least a quarter of
/// the tallest. Shading, a tinted header or highlighter is darker than the
/// paper, so it can add a peak below the paper but never moves it, even when
/// it covers more of the page.
///
/// **The grain width** is one sigma of the paper's noise, read on its light
/// side, where no content is: how far above the paper level 68% of the pixels
/// within [`WHITEN_GRAIN_WINDOW`] above it sit (a half-normal's sigma). Paper
/// the scanner clipped (at [`CLIPPED_PAPER`] or above) has no light side, so
/// its dark side is read the same way. Capped at [`WHITEN_MAX_GRAIN`].
fn paper_level(histogram: &[u64; 256]) -> (u8, u8) {
    let count = |level: u8| histogram.get(usize::from(level)).copied().unwrap_or(0);
    let smoothed = |level: u8| {
        (level.saturating_sub(2)..=level.saturating_add(2))
            .map(count)
            .sum::<u64>()
    };
    let tallest = (128_u8..=255).map(smoothed).max().unwrap_or(0);
    let is_peak = |level: u8| {
        let height = smoothed(level);
        height.saturating_mul(4) >= tallest.saturating_mul(PEAK_SHARE_QUARTERS)
            && height > 0
            && (level.saturating_sub(PEAK_REACH).max(128)..=level.saturating_add(PEAK_REACH))
                .all(|other| smoothed(other) <= height)
    };
    let peak = (128_u8..=255).rev().find(|level| is_peak(*level)).unwrap_or(255);
    // The smoothing spreads a peak over five bins; the paper level is the
    // tallest raw bin among them (a clipped page's 255 sits at the edge).
    let paper = (peak.saturating_sub(2)..=peak.saturating_add(2))
        .max_by_key(|level| count(*level))
        .unwrap_or(peak);

    // Half-normal sigma: the distance from the paper level within which 68%
    // of the pixels on the measured side lie, half the paper bin counting on
    // each side. Clean paper (all of it in one bin) has no grain, which is
    // what makes whitening idempotent: a whitened page reads as clean.
    let centre = (0_u8, count(paper) / 2);
    let side: Vec<(u8, u64)> = if paper >= CLIPPED_PAPER {
        (paper.saturating_sub(WHITEN_GRAIN_WINDOW)..paper)
            .rev()
            .map(|level| (paper.saturating_sub(level), count(level)))
            .collect()
    } else {
        (paper.saturating_add(1)..=paper.saturating_add(WHITEN_GRAIN_WINDOW))
            .map(|level| (level.saturating_sub(paper), count(level)))
            .collect()
    };
    let side: Vec<(u8, u64)> = std::iter::once(centre).chain(side).collect();
    let total: u64 = side.iter().map(|(_, n)| *n).sum();
    let mut seen = 0_u64;
    let mut grain = 0_u8;
    for (distance, n) in side {
        seen = seen.saturating_add(n);
        if seen.saturating_mul(1000) >= total.saturating_mul(683) && total > 0 {
            grain = distance;
            break;
        }
    }
    (paper, grain.min(WHITEN_MAX_GRAIN))
}

/// The level at and above which a gray document page's paper is lifted to
/// white, `sigmas` grain widths below the paper level; `None` when the page
/// must be left alone.
///
/// The rule, every condition required:
///
/// * the image is 8-bit gray, so a colour capture, and with it every photograph taken in
///   colour, is never whitened;
/// * the paper level is at least [`WHITEN_PAPER_FLOOR`];
/// * the paper has grain (a width of at least one level): a page whose paper is already clean
///   white, such as a rendered PDF or a page this function has already whitened, has nothing to
///   lift, which is what makes whitening idempotent;
/// * at least half the page is paper, meaning at or above the paper level less
///   [`PAPER_CLASS_SIGMAS`] grain widths, so a photo-like page with no dominant paper is left
///   alone. That criterion does not depend on `sigmas`: a page is a document or not the
///   same way at every strength, and only the clip point moves.
///
/// The threshold is never under [`WHITEN_MIN_THRESHOLD`], so strokes are
/// never touched. Measured on the image as captured; the caller keeps the
/// result with the page so the thumbnail, the inspector and the bake all
/// apply the same one.
#[must_use]
pub fn whiten_threshold(image: &DynamicImage, sigmas: u8) -> Option<u8> {
    let DynamicImage::ImageLuma8(gray) = image else {
        return None;
    };
    let histogram = luma_histogram(gray);
    let (paper, grain) = paper_level(&histogram);
    if paper < WHITEN_PAPER_FLOOR || grain == 0 {
        return None;
    }
    let paper_floor = paper.saturating_sub(grain.saturating_mul(PAPER_CLASS_SIGMAS));
    let total: u64 = histogram.iter().sum();
    let on_paper: u64 = histogram.iter().skip(usize::from(paper_floor)).sum();
    if on_paper.saturating_mul(2) < total {
        return None;
    }
    // Never closer to the paper than two grain widths (the grain itself), never
    // further than `WHITEN_MAX_DEPTH` (faint marks), never under the stroke
    // floor.
    Some(
        paper
            .saturating_sub(grain.saturating_mul(sigmas))
            .max(paper.saturating_sub(WHITEN_MAX_DEPTH))
            .min(paper.saturating_sub(grain.saturating_mul(PAPER_CLASS_SIGMAS)))
            .max(WHITEN_MIN_THRESHOLD),
    )
}

/// Grain widths below the paper level within which a pixel counts as paper
/// when deciding whether a page is a document: the Light strength's own
/// distance, so no strength classifies more loosely than Light.
const PAPER_CLASS_SIGMAS: u8 = 2;

/// The per-level table [`apply_whiten`] applies: unchanged up to
/// `threshold - WHITEN_RAMP_WIDTH`, white from `threshold`, and a straight
/// line between.
#[must_use]
pub fn whiten_table(threshold: u8) -> [u8; 256] {
    let knee = threshold.saturating_sub(WHITEN_RAMP_WIDTH);
    let span = u32::from(threshold.saturating_sub(knee)).max(1);
    let mut table = [0_u8; 256];
    for (level, out) in (0_u8..=255).zip(table.iter_mut()) {
        *out = if level >= threshold {
            255
        } else if level > knee {
            let along = u32::from(level.saturating_sub(knee));
            let lift = u32::from(255_u8.saturating_sub(knee))
                .saturating_mul(along)
                .checked_div(span)
                .unwrap_or(0);
            u8::try_from(u32::from(knee).saturating_add(lift)).unwrap_or(255)
        } else {
            level
        };
    }
    table
}

/// Lift a gray page's paper to white at `threshold` ([`whiten_table`]).
///
/// The one function the capture's thumbnail, the inspector and the bake all call.
/// Anything but an 8-bit gray image is returned unchanged: only gray pages
/// are ever given a threshold.
#[must_use]
pub fn apply_whiten(image: &DynamicImage, threshold: u8) -> DynamicImage {
    let DynamicImage::ImageLuma8(gray) = image else {
        return image.clone();
    };
    let table = whiten_table(threshold);
    let mut lifted = gray.clone();
    for pixel in lifted.pixels_mut() {
        let Luma([level]) = *pixel;
        *pixel = Luma([table.get(usize::from(level)).copied().unwrap_or(level)]);
    }
    DynamicImage::ImageLuma8(lifted)
}

#[cfg(test)]
mod whiten_tests {
    #[allow(unused_imports)]
    use crate::image_ops::*;
    #[allow(unused_imports)]
    use image::{
        DynamicImage,
        GrayImage,
        Luma,
        Rgb,
        RgbImage,
        Rgba,
        RgbaImage,
    };

    use super::*;
    use image::ColorType;

    /// A gray scanned text page, small: paper at 236 with scanner-like grain
    /// (a sum of four uniform draws, sigma about 4.6), word-shaped bars of ink
    /// at 45 with a one-pixel soft edge at 140 on each side, and along the
    /// bottom tenth a 0-255 gradient strip, so every level of the whitening
    /// table is exercised and a threshold off by one changes the pixels
    ///.
    fn grainy_text_page() -> DynamicImage {
        grainy_page(None)
    }

    /// [`grainy_text_page`], with the paper of rows `first..end` at `level`
    /// (`shade` is `(first, end, level)`) rather than 236: a band of light
    /// shading, a tinted header, or (in gray) highlighter, the same grain on top.
    fn grainy_page(shade: Option<(u32, u32, i16)>) -> DynamicImage {
        let mut seed = 0x9E37_79B9_u32;
        let mut uniform = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            i16::try_from(seed % 9).unwrap().saturating_sub(4)
        };
        DynamicImage::ImageLuma8(GrayImage::from_fn(600, 800, |x, y| {
            let line = y % 40;
            let word = (x.saturating_mul(7) ^ (y / 40).saturating_mul(13)) % 90;
            let inside = (40..560).contains(&x) && (40..680).contains(&y) && word < 70;
            let level: i16 = if y >= 720 {
                i16::try_from(x.saturating_mul(255) / 599).unwrap()
            } else if inside && (12..24).contains(&line) {
                45
            } else if inside && (line == 11 || line == 24) {
                140
            } else {
                let grain = uniform()
                    .saturating_add(uniform())
                    .saturating_add(uniform())
                    .saturating_add(uniform());
                let paper = shade
                    .as_ref()
                    .filter(|(first, end, _)| (*first..*end).contains(&y))
                    .map_or(236, |(_, _, level)| *level);
                paper.saturating_add(grain)
            };
            Luma([u8::try_from(level.clamp(0, 255)).unwrap()])
        }))
    }

    fn histogram_of(image: &DynamicImage) -> [u64; 256] {
        luma_histogram(&image.to_luma8())
    }

    #[test]
    fn light_shading_does_not_move_the_paper_level() {
        // shading, a tinted header or highlighter counted as
        // grain, so the page carrying them was whitened harder (212 -> 179).
        // The paper is the brightest dominant peak; its grain is read on the
        // light side, where content cannot be.
        let plain = paper_level(&histogram_of(&grainy_text_page()));
        let shaded = grainy_page(Some((40, 360, 215)));
        assert_eq!(
            paper_level(&histogram_of(&shaded)),
            plain,
            "40% of the page shaded at 215"
        );
        for sigmas in [2, 3, 4] {
            let threshold = whiten_threshold(&shaded, sigmas);
            assert!(
                threshold.is_none() || threshold == whiten_threshold(&grainy_text_page(), sigmas),
                "a shaded page is never whitened harder: {threshold:?} at {sigmas}"
            );
        }
        let highlighted = grainy_page(Some((100, 220, 226)));
        assert_eq!(
            paper_level(&histogram_of(&highlighted)),
            plain,
            "15% highlighted at 226"
        );
        for sigmas in [2, 3, 4] {
            assert_eq!(
                whiten_threshold(&highlighted, sigmas),
                whiten_threshold(&grainy_text_page(), sigmas),
                "{sigmas}"
            );
        }
    }

    /// Grainy paper at 236 with a photo-like block over rows `photo`: tones
    /// 40-240 in a diagonal ramp with grain, like a printed photograph.
    fn page_with_photo(photo: &std::ops::Range<u32>) -> DynamicImage {
        let base = grainy_page(None).to_luma8();
        DynamicImage::ImageLuma8(GrayImage::from_fn(600, 800, |x, y| {
            if photo.contains(&y) {
                let tone = (x.saturating_add(y.saturating_mul(2)) % 200).saturating_add(40);
                let grain = (x.wrapping_mul(31) ^ y.wrapping_mul(17)) % 7;
                Luma([u8::try_from(tone.saturating_add(grain).min(255)).unwrap()])
            } else {
                *base.get_pixel(x, y)
            }
        }))
    }

    #[test]
    fn a_page_is_classified_the_same_way_at_every_strength() {
        // "paper is at least half the page" was measured at each
        // strength's own threshold, so Strong (a lower one) whitened a
        // half-page photo that Light and Standard skipped. One fixed
        // criterion now decides; only the clip point moves with strength.
        // Sweep the photo's share of the page across the boundary.
        for end in (160..=360).step_by(4) {
            let rows = 0..end;
            let page = page_with_photo(&rows);
            let classified: Vec<bool> = [2, 3, 4]
                .iter()
                .map(|sigmas| whiten_threshold(&page, *sigmas).is_some())
                .collect();
            assert!(
                classified.iter().all(|whitened| *whitened == classified[0]),
                "photo over rows {rows:?}: {classified:?}"
            );
        }
    }

    /// Paper at 236 with wide grain (a sum of four uniform draws in
    /// -18..=18, sigma about 21, credited at the 12-level cap) and bars of
    /// ink, so every strength's clip point meets a guard.
    fn noisy_paper_page() -> DynamicImage {
        let mut seed = 0x0BAD_5EED_u32;
        let mut uniform = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            i16::try_from(seed % 37).unwrap().saturating_sub(18)
        };
        DynamicImage::ImageLuma8(GrayImage::from_fn(400, 400, |x, y| {
            let level = if (y % 40) < 6 && x > 40 {
                45
            } else {
                let grain = uniform()
                    .saturating_add(uniform())
                    .saturating_add(uniform())
                    .saturating_add(uniform());
                236_i16.saturating_add(grain / 2)
            };
            Luma([u8::try_from(level.clamp(0, 255)).unwrap()])
        }))
    }

    #[test]
    fn the_clip_point_stays_between_two_grain_widths_and_forty_levels_below_the_paper() {
        // Faded fax text at 185 on 225 paper lost 53% at Strong (review).
        // Whatever the grain and the strength, whitening starts no closer to
        // the paper than two grain widths and no further than 40 levels.
        for page in [grainy_text_page(), noisy_paper_page()] {
            let (paper, grain) = paper_level(&histogram_of(&page));
            for sigmas in [0, 1, 2, 3, 4, 6] {
                let Some(threshold) = whiten_threshold(&page, sigmas) else {
                    panic!("a document page");
                };
                assert!(
                    threshold <= paper.saturating_sub(grain.saturating_mul(2)),
                    "{threshold} above {paper} - 2 x {grain} at {sigmas}"
                );
                assert!(
                    threshold >= paper.saturating_sub(WHITEN_MAX_DEPTH).max(WHITEN_MIN_THRESHOLD),
                    "{threshold} more than {WHITEN_MAX_DEPTH} below {paper} at {sigmas}"
                );
            }
        }
    }

    #[test]
    fn the_grain_width_is_about_one_sigma_of_the_paper() {
        // Four uniform draws in -4..=4: sigma 5.2.
        let (paper, grain) = paper_level(&histogram_of(&grainy_text_page()));
        assert_eq!(paper, 236);
        assert!((4..=6).contains(&grain), "{grain}");
    }

    fn strokes(image: &DynamicImage) -> usize {
        image.to_luma8().pixels().filter(|pixel| pixel.0[0] <= 128).count()
    }

    #[test]
    fn a_grainy_gray_page_is_whitened_below_its_paper_and_its_strokes_survive() {
        let page = grainy_text_page();
        let threshold = whiten_threshold(&page, 3).expect("a gray page with grainy paper is whitened");
        assert!((WHITEN_MIN_THRESHOLD..236).contains(&threshold), "{threshold}");
        let lifted = apply_whiten(&page, threshold);
        let (before, after) = (strokes(&page), strokes(&lifted));
        assert!(before > 10_000, "the fixture has text: {before}");
        assert!(
            before.abs_diff(after).saturating_mul(100) <= before,
            "strokes within 1%: {before} -> {after}"
        );
        let paper = lifted.to_luma8().pixels().filter(|pixel| pixel.0[0] == 255).count();
        assert!(paper.saturating_mul(2) > 600 * 800, "the paper is white: {paper}");
        assert!(encode_png(&lifted).unwrap().len() < encode_png(&page).unwrap().len() / 2);
    }

    #[test]
    fn whitening_is_idempotent() {
        // A whitened page's paper is clean white: nothing to lift, so a second
        // pass of the same pipeline leaves it byte for byte.
        let page = grainy_text_page();
        let once = apply_whiten(&page, whiten_threshold(&page, 3).unwrap());
        assert_eq!(whiten_threshold(&once, 3), None);
        assert_eq!(whiten_threshold(&once, 4), None, "at any strength");
    }

    #[test]
    fn a_stronger_setting_whitens_from_further_below_the_paper() {
        let page = grainy_text_page();
        let [light, standard, strong] = [2, 3, 4].map(|sigmas| whiten_threshold(&page, sigmas).unwrap());
        assert!(light > standard && standard > strong, "{light} {standard} {strong}");
    }

    #[test]
    fn photographs_colour_and_clean_pages_are_left_alone() {
        assert_eq!(
            whiten_threshold(&photographic_gray(), 3),
            None,
            "no dominant paper: a photograph"
        );
        assert_eq!(
            whiten_threshold(&photo_on_a_light_backdrop(), 3),
            None,
            "a light, grainy backdrop under a fifth of the frame is not paper"
        );
        let colour = DynamicImage::ImageRgb8(grainy_text_page().to_rgb8());
        assert_eq!(whiten_threshold(&colour, 3), None, "a colour capture is never whitened");
        assert_eq!(apply_whiten(&colour, 200), colour, "nor changed if asked");
        let clean = DynamicImage::ImageLuma8(GrayImage::from_fn(300, 400, |x, y| {
            Luma([if (x / 10 + y / 10) % 7 == 0 { 0 } else { 255 }])
        }));
        assert_eq!(whiten_threshold(&clean, 3), None, "white paper has nothing to lift");
    }

    /// A gray photograph (mid-tones, 60-170) filling four fifths of the frame
    /// over a light grainy backdrop at about 236: its light half's mode looks
    /// like paper, but paper does not dominate the page.
    fn photo_on_a_light_backdrop() -> DynamicImage {
        let mut seed = 0x1234_5679_u32;
        DynamicImage::ImageLuma8(GrayImage::from_fn(500, 500, |x, y| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let grain = seed % 9;
            let level = if y < 400 {
                ((x.saturating_mul(3).saturating_add(y)) % 110)
                    .saturating_add(60)
                    .saturating_add(grain)
            } else {
                grain.saturating_add(232)
            };
            Luma([u8::try_from(level).unwrap()])
        }))
    }

    /// A gray gradient with grain over the whole frame: no paper.
    fn photographic_gray() -> DynamicImage {
        let mut seed = 0x2545_F491_u32;
        DynamicImage::ImageLuma8(GrayImage::from_fn(400, 500, |x, y| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let base = (x.saturating_add(y)).saturating_mul(200) / 900;
            Luma([u8::try_from(base.saturating_add(30).saturating_add(seed % 9)).unwrap()])
        }))
    }

    #[test]
    fn the_whitening_table_never_touches_a_stroke_and_ramps_to_white() {
        let table = whiten_table(WHITEN_MIN_THRESHOLD);
        for level in 0..=128_u8 {
            assert_eq!(table[usize::from(level)], level, "{level}");
        }
        assert_eq!(table[usize::from(WHITEN_MIN_THRESHOLD)], 255);
        assert!(
            table.windows(2).all(|pair| pair[0] <= pair[1]),
            "monotonic: no new edges"
        );
    }

    #[test]
    fn inspector_and_bake_file_the_same_whitened_pixels() {
        // Shown == filed: the inspector's full view and the baked page carry
        // identical pixels for a whitened, straightened, turned page.
        let page = grainy_text_page();
        let png = encode_png(&page).unwrap();
        let threshold = whiten_threshold(&page, 3).unwrap();
        // The gradient strip makes a level off by one visible.
        for off_by_one in [threshold.saturating_sub(1), threshold.saturating_add(1)] {
            assert_ne!(
                bake_page_whitened(&png, Some(off_by_one), None, Orientation::Upright, Background::Light).unwrap(),
                bake_page_whitened(&png, Some(threshold), None, Orientation::Upright, Background::Light).unwrap(),
                "{off_by_one} vs {threshold}"
            );
        }
        for orientation in [Orientation::Upright, Orientation::Clockwise90] {
            let (shown, width, height) =
                inspect_rgba(&png, Some(threshold), Some(2.0), orientation, 4000, Background::Light).unwrap();
            let (baked, _) =
                bake_page_whitened(&png, Some(threshold), Some(2.0), orientation, Background::Light).unwrap();
            let filed = decode(&baked).unwrap();
            assert_eq!(filed.color(), ColorType::L8);
            assert_eq!(
                (width, height),
                (
                    usize::try_from(filed.width()).unwrap(),
                    usize::try_from(filed.height()).unwrap()
                )
            );
            assert_eq!(shown, filed.to_rgba8().into_raw(), "{orientation:?}");
        }
    }

    #[test]
    fn without_a_threshold_the_bake_is_unchanged() {
        let png = encode_png(&grainy_text_page()).unwrap();
        assert_eq!(
            bake_page_whitened(&png, None, None, Orientation::Upright, Background::Light).unwrap(),
            (png.clone(), BakedEncoding::AsCaptured)
        );
        // Against the pre-whitening encoder called directly, not against
        // `bake_page`, which now delegates here.
        assert_eq!(
            bake_page_whitened(&png, None, Some(2.0), Orientation::Clockwise90, Background::Light).unwrap(),
            (
                bake_with_deskew(&png, Some(2.0), Orientation::Clockwise90).unwrap(),
                BakedEncoding::Png
            )
        );
        let (whitened, encoding) =
            bake_page_whitened(&png, Some(200), None, Orientation::Upright, Background::Light).unwrap();
        assert_eq!(encoding, BakedEncoding::Png, "a whitened page is re-encoded");
        assert_ne!(whitened, png);
    }
}
