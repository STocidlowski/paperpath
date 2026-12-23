//! Read the words on a page, to make a scanned PDF searchable.
//!
//! [`recognize`] takes a page's image and answers its words and where they
//! are, as [`PageText`], which is what
//! [`pages_to_pdf_with_text`](crate::pdf::pages_to_pdf_with_text) writes as
//! invisible text; [`searchable_pdf`](crate::pdf::searchable_pdf) does both.
//! [`availability`] says whether there is anything to recognise with, so an
//! application can decide whether to offer it.
//!
//! **The words are for finding a document and for nothing else.** A
//! recogniser is wrong most often in exactly the places that matter: on
//! drawn test pages Windows' recogniser read `ICD-10` as `ICD-IO` and
//! `E11.9` as `El 1.9` in every font and a dose of `10 mg` as `IO mg` in one,
//! and Tesseract read `E11.9` as `H11.9` in another. Nothing should take a name, a
//! date, a dose, a code or an amount from this module's output, and nothing
//! in this crate does. The words are also whatever was on the page, which
//! may be personal: this module logs counts and times and never a word, and
//! [`PageText`] and [`Word`] print none under `{:?}`.
//!
//! ## Which engine
//!
//! The crate bundles none. With the `ocr` feature:
//!
//! * **Windows** uses the recogniser built into Windows,
//!   `Windows.Media.Ocr`. It is in every Windows 10 and 11 (Microsoft
//!   documents the class as "introduced in 10.0.10240.0", the first Windows
//!   10, and Rust's Windows targets need Windows 10), but it only reads the languages whose recognisers are
//!   installed, which follow the Windows display languages; a Windows with
//!   none answers [`OcrError::NoLanguage`], and a Windows edition without
//!   the component answers [`OcrError::EngineMissing`] when it cannot be
//!   started. It gives no confidence for a word.
//!
//!   Microsoft's documentation of the namespace says: "APIs in the
//!   Windows.Media.Ocr namespace are only supported for desktop apps with
//!   package identity. This means that the app is installed and run from an
//!   MSIX package." This crate calls them from an ordinary
//!   program with no package, which works on the Windows 11 it was tried on
//!   and is what Microsoft's own samples for Rust do, but it is not what the
//!   documentation promises: treat it as working and unsupported.
//!
//!   Any thread may call [`recognize`], whatever COM apartment it has set up
//!   or not: the work is done on a thread of its own that lives for the
//!   call. It blocks for a few tenths of a second a page, so do not call it
//!   from the thread that draws the window.
//! * **Linux and other Unix** run the `tesseract` program when it is on
//!   `PATH`, and answer [`OcrError::EngineMissing`] when it is not. It is a
//!   package on every distribution (`tesseract-ocr` on Debian and Ubuntu)
//!   with a package a language. The page is handed to it on its standard
//!   input and the words read from its standard output: no file is written.
//!   It gives a confidence for each word ([`Word::confidence`]). Run for real
//!   with Tesseract 5.5.0 on Debian 13, in a container; not on a desktop,
//!   and with no older Tesseract.
//! * **wasm**, and any build without the feature, has no engine:
//!   [`OcrError::NotAvailable`].
//!
//! The two engines do not read a page alike, so the same scan made
//! searchable on two platforms will not hold the same words.
//!
//! ## Which way up
//!
//! Neither engine says that a page is upside down; both return confident
//! rubbish, and Windows' does for a page on its side as well. With
//! [`OcrOptions::detect_orientation`], which is on by default, readings at
//! different turns are compared and the best is kept: see there for how, and
//! what it costs. The words always come back in the frame of the image that
//! was given, with [`PageText::rotation`] saying how its text is turned, so
//! the text layer lands on the print whichever way the page lies.
//!
//! Tesseract reads a page lying on one of its sides as it lies and gives
//! each word's outer box in the image. Such a page comes back with a
//! rotation a quarter turn short of the truth and rectangles that are tall
//! where the words are: they still cover the print, which is what search
//! and selection need. In the same way its rectangles on a crooked page are
//! the words' outer boxes, with no angle, where Windows' recogniser gives the
//! angle and rectangles that turn with it. And Tesseract reads a crooked
//! page worse: of three drawn pages turned 1.5 and 3 degrees it read two in
//! full and lost a third of the words of the other, where Windows'
//! recogniser lost none. Straighten a page first
//! ([`image_ops::deskew_document`]) where that matters.

use std::time::Duration;

use image::{
    DynamicImage,
    GrayImage,
    imageops::FilterType,
};
use thiserror::Error;

pub use crate::pdf::{
    PageText,
    Word,
};
use crate::image_ops;

#[cfg(all(feature = "ocr", not(target_arch = "wasm32"), any(not(windows), test)))]
mod tesseract;
#[cfg(all(feature = "ocr", windows))]
mod windows;

/// A recogniser this crate knows how to drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OcrEngine {
    /// `Windows.Media.Ocr`, the recogniser that comes with Windows.
    Windows,
    /// The `tesseract` program.
    Tesseract,
}

/// Whether text can be recognised here, and in what.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OcrAvailability {
    /// The engine [`recognize`] would use, when there is one that works.
    pub engine: Option<OcrEngine>,
    /// The languages it can read, as it names them: `en-US` from Windows,
    /// `eng` from Tesseract. One of these is what [`OcrOptions::language`]
    /// takes.
    pub languages: Vec<String>,
    /// Why there is no engine, when there is none.
    pub unavailable: Option<OcrError>,
}

impl OcrAvailability {
    /// Whether [`recognize`] has an engine and a language to work with.
    #[must_use]
    pub const fn is_available(&self) -> bool {
        self.engine.is_some()
    }

    fn none(reason: OcrError) -> Self {
        Self {
            engine: None,
            languages: Vec::new(),
            unavailable: Some(reason),
        }
    }
}

/// What [`recognize`] is told beyond the image.
///
/// More will be added: start from [`OcrOptions::default`] and set what
/// differs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OcrOptions {
    /// The language to read, as [`OcrAvailability::languages`] names it.
    ///
    /// [`None`], the default, lets the engine choose: Windows takes the
    /// first of the user's languages it has a recogniser for and then any
    /// recogniser it has; Tesseract is given `eng` when that is installed
    /// and otherwise the first language it lists.
    pub language: Option<String>,
    /// Check which way up the page is, and read it that way. On by default.
    ///
    /// Neither engine says which way up a page is, and a page read the
    /// wrong way up comes back as confident rubbish, some of it real words.
    /// So readings are compared by how much of each is the kind of word a
    /// page is made of (letters with a vowel among them, numbers):
    ///
    /// 1. The page is read as it lies.
    /// 2. The third of it with the most words is read again upside down. If
    ///    that reads better than the same third did, the whole page is read
    ///    upside down and the better of the two is kept.
    /// 3. If what is kept is thin (few plausible words for the number of
    ///    words, or few at all), the page is read on each side as well, and
    ///    the best of all is kept. A page with no word as it lies and none on
    ///    its side is taken as blank.
    ///
    /// So an upright page of text costs about half as much again as one
    /// reading (measured: 0.31 s against 0.20 s a page with Windows'
    /// recogniser), one upside down a reading more than that, and one on its
    /// side, or with only a few words on it, four or five readings.
    ///
    /// Measured on 28 drawn pages at each of the four turns. With Windows'
    /// recogniser the turn was found every time (for the test page of four
    /// words, by a margin of one word). With Tesseract every upright page
    /// was left upright and every upside-down page was found, one of them
    /// through a reading on its side; a page on a side Tesseract reads as it
    /// lies or upside down from that, and it was returned so (where the
    /// words then land was checked on one of the pages, not on all). With
    /// Tesseract a page took 2.3 s where one reading took 1.6 s. [`image_ops::estimate_orientation`] was tried
    /// for the same job: it is a hundred times quicker and was never wrong,
    /// but it named the turn for only a quarter of the turned pages.
    ///
    /// Off, the page is read once as it lies.
    pub detect_orientation: bool,
    /// How long one run of an engine that is a separate program may take
    /// before it is stopped: [`OcrError::TimedOut`]. Two minutes by default.
    /// The Windows recogniser is not a program and is not timed.
    pub timeout: Duration,
}

impl Default for OcrOptions {
    fn default() -> Self {
        Self {
            language: None,
            detect_orientation: true,
            timeout: Duration::from_secs(120),
        }
    }
}

/// Why a page was not read.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum OcrError {
    /// This build has no recogniser: the `ocr` feature is off, or the
    /// platform (wasm) has none.
    #[error("text recognition is not part of this build")]
    NotAvailable,
    /// The recogniser is not on this machine: Windows' own could not be
    /// started, or there is no `tesseract` program.
    #[error("no text recogniser was found: {detail}")]
    EngineMissing {
        /// What was looked for and how it failed. Never page content.
        detail: String,
    },
    /// The recogniser is there and has no language to read with: the one
    /// asked for is not installed, or none is.
    #[error("the text recogniser has no language to read with (wanted: {})", .wanted.as_deref().unwrap_or("any"))]
    NoLanguage {
        /// The language asked for, when one was.
        wanted: Option<String>,
    },
    /// The image is larger than this module will read: more than
    /// [`MAX_PIXELS`] pixels. A page over an engine's own limit on a side is
    /// read smaller, and is not this.
    #[error("the image is too large to read text from ({width} x {height} pixels)")]
    ImageTooLarge {
        /// The image's width, in pixels.
        width: u32,
        /// The image's height, in pixels.
        height: u32,
    },
    /// The recogniser was run and did not answer in time.
    #[error("the text recogniser did not answer within {seconds} seconds")]
    TimedOut {
        /// The limit, in seconds.
        seconds: u64,
    },
    /// The recogniser failed.
    #[error("the text recogniser failed: {detail}")]
    Failed {
        /// What the recogniser said about itself. Never page content.
        detail: String,
    },
}

/// The most pixels an image may have to be read: 400 million, a sheet of
/// 20,000 pixels a side. A legal page at 600 dpi is 43 million.
pub const MAX_PIXELS: u64 = 400_000_000;

/// What an engine made of one image, read as it lies.
struct Reading {
    /// The words, in the frame of the image the engine was given, each
    /// rectangle centred where the word is (see [`Word`]).
    words: Vec<Word>,
    /// How far the engine found the text turned, in degrees clockwise.
    skew: f32,
}

/// Which engine [`recognize`] would use here, and the languages it has.
///
/// On Windows this asks the system which recognisers are installed; elsewhere
/// it runs `tesseract --list-langs`, for at most ten seconds. Neither reads a
/// page.
#[must_use]
pub fn availability() -> OcrAvailability {
    #[cfg(all(feature = "ocr", windows))]
    {
        match windows::languages() {
            Ok(languages) if languages.is_empty() => OcrAvailability::none(OcrError::NoLanguage { wanted: None }),
            Ok(languages) => OcrAvailability {
                engine: Some(OcrEngine::Windows),
                languages,
                unavailable: None,
            },
            Err(error) => OcrAvailability::none(error),
        }
    }
    #[cfg(all(feature = "ocr", not(windows), not(target_arch = "wasm32")))]
    {
        match tesseract::languages(tesseract::TESSERACT) {
            Ok(languages) if languages.is_empty() => OcrAvailability::none(OcrError::NoLanguage { wanted: None }),
            Ok(languages) => OcrAvailability {
                engine: Some(OcrEngine::Tesseract),
                languages,
                unavailable: None,
            },
            Err(error) => OcrAvailability::none(error),
        }
    }
    #[cfg(any(not(feature = "ocr"), target_arch = "wasm32"))]
    {
        OcrAvailability::none(OcrError::NotAvailable)
    }
}

/// Read the words on `image`.
///
/// The image is read in gray, flattened onto white if it has transparency.
/// The words come back in reading order as the engine gives it, their
/// rectangles in `image`'s own pixels whatever was done to read it (made
/// smaller for an engine's limit, straightened, turned), with
/// [`PageText::rotation`] set for a page whose text is not level. A page with
/// nothing on it answers no words, which is not an error.
///
/// It blocks: a few tenths of a second a page with Windows' recogniser, a
/// second or several with Tesseract, and up to four times that for a page
/// that is not upright (see [`OcrOptions::detect_orientation`]).
///
/// # Errors
/// [`OcrError::NotAvailable`], [`OcrError::EngineMissing`] and
/// [`OcrError::NoLanguage`] when there is nothing to read with, which
/// [`availability`] tells beforehand; [`OcrError::ImageTooLarge`];
/// [`OcrError::TimedOut`] and [`OcrError::Failed`] from the engine.
pub fn recognize(image: &DynamicImage, options: &OcrOptions) -> Result<PageText, OcrError> {
    #[cfg(all(feature = "ocr", not(target_arch = "wasm32")))]
    {
        recognize_with(image, options, &|gray| read(gray, options))
    }
    // Answered before anything is done with the page: there is nothing to
    // prepare it for, and wasm has no clock for the timing either.
    #[cfg(any(not(feature = "ocr"), target_arch = "wasm32"))]
    {
        let _ = (image, options);
        Err(OcrError::NotAvailable)
    }
}

/// One reading by this build's engine.
#[cfg(all(feature = "ocr", not(target_arch = "wasm32")))]
fn read(image: &GrayImage, options: &OcrOptions) -> Result<Reading, OcrError> {
    #[cfg(windows)]
    {
        windows::read(image, options.language.as_deref())
    }
    #[cfg(not(windows))]
    {
        tesseract::read(tesseract::TESSERACT, image, options.language.as_deref(), options.timeout)
    }
}

/// [`recognize`] over any engine: the part that decides which way up the
/// page is and puts the words back in the frame of the image as given.
#[cfg_attr(any(not(feature = "ocr"), target_arch = "wasm32"), allow(dead_code))]
fn recognize_with(image: &DynamicImage, options: &OcrOptions, engine: &dyn Fn(&GrayImage) -> Result<Reading, OcrError>) -> Result<PageText, OcrError> {
    let (width, height) = (image.width(), image.height());
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(OcrError::ImageTooLarge { width, height });
    }
    if width == 0 || height == 0 {
        return Ok(PageText::default());
    }
    let gray = if image.color().has_alpha() { image_ops::flatten_on_white(image).into_luma8() } else { image.to_luma8() };

    let started = std::time::Instant::now();
    let readings = std::cell::Cell::new(0_u32);
    let engine = |image: &GrayImage| {
        readings.set(readings.get() + 1);
        engine(image)
    };
    let mut best = (0_u32, engine(&gray)?);
    if options.detect_orientation {
        let read_turned = |quarter_turns: u32, best: &mut (u32, Reading)| -> Result<(), OcrError> {
            let turned = match quarter_turns {
                1 => image::imageops::rotate90(&gray),
                2 => image::imageops::rotate180(&gray),
                _ => image::imageops::rotate270(&gray),
            };
            let reading = engine(&turned)?;
            // The earlier reading keeps a tie: as it lies before turned.
            if weight(&reading.words) > weight(&best.1.words) {
                *best = (quarter_turns, reading);
            }
            Ok(())
        };
        // Upside down? Asked of the busiest third of the page only.
        let mut tried_upside_down = false;
        if let Some((top, bottom)) = busiest_band(&best.1.words, height) {
            let band = image::imageops::crop_imm(&gray, 0, top, width, bottom - top).to_image();
            let as_it_lies = weight_between(&best.1.words, top, bottom);
            let turned = weight(&engine(&image::imageops::rotate180(&band))?.words);
            if turned > as_it_lies {
                read_turned(2, &mut best)?;
                tried_upside_down = true;
            }
        }
        // On its side? Asked only when neither way up reads like a page.
        if reads_poorly(&best.1.words) {
            let nothing_yet = best.1.words.is_empty();
            read_turned(1, &mut best)?;
            // No word either way is a blank page, and is left at that.
            if !(nothing_yet && best.1.words.is_empty()) {
                read_turned(3, &mut best)?;
                // Still as it lies, and still thin: the one turn left.
                if !tried_upside_down && best.0 == 0 {
                    read_turned(2, &mut best)?;
                }
            }
        }
    }
    let (quarter_turns, reading) = best;
    let text = in_given_frame(reading, quarter_turns, width, height);
    // Counts and times only: the words are the page's.
    log::debug!(
        "ocr: {} word(s) from a {width}x{height} page in {:.0?} and {} reading(s); text turned {:.1} degrees",
        text.words.len(),
        started.elapsed(),
        readings.get(),
        text.rotation
    );
    Ok(text)
}

/// A reading of the image turned `quarter_turns` clockwise, as words on the
/// image before it was turned, which is `width` by `height`.
///
/// Each word's centre is carried back through the turn and its rectangle
/// keeps its size, which is how [`Word`] describes a word on turned text. A
/// page that had to be turned clockwise to be read has text that is turned
/// the other way by as much.
fn in_given_frame(reading: Reading, quarter_turns: u32, width: u32, height: u32) -> PageText {
    // Pixel sizes are far inside what an f32 holds exactly.
    #[allow(clippy::cast_precision_loss)]
    let (width, height) = (width as f32, height as f32);
    let mut words = reading.words;
    for word in &mut words {
        let (x, y) = (word.left + word.width / 2.0, word.top + word.height / 2.0);
        let (x, y) = match quarter_turns {
            // A quarter clockwise sent (x, y) to (height - y, x).
            1 => (y, height - x),
            2 => (width - x, height - y),
            // A quarter anticlockwise sent (x, y) to (y, width - x).
            3 => (width - y, x),
            _ => (x, y),
        };
        word.left = x - word.width / 2.0;
        word.top = y - word.height / 2.0;
    }
    let unturned = match quarter_turns {
        1 => 270.0,
        2 => 180.0,
        3 => 90.0,
        _ => 0.0,
    };
    let mut text = PageText::new(words);
    text.rotation = (unturned + reading.skew).rem_euclid(360.0);
    text
}

/// What a word counts for in a reading's [`weight`]: its length when it is the
/// kind of word a page read the right way up is full of, and nothing when it
/// is not. There is no dictionary to ask, so the kinds are two:
///
/// * letters only, three or more, and among them (when they are Latin
///   letters) both a vowel and a consonant;
/// * a number: two or more characters, digits with the marks numbers, dates
///   and times are written with.
///
/// Punctuation round the word is taken off first. A page read upside down
/// or on its side comes back as fragments: one and two letters, runs of
/// consonants, letters mixed with digits and marks.
fn word_weight(word: &str) -> usize {
    let core = word.trim_matches(|c: char| !c.is_alphanumeric());
    let length = core.chars().count();
    let counts = if core.chars().all(char::is_alphabetic) {
        let vowels = core.chars().filter(|c| matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u' | 'y')).count();
        length >= 3 && (!core.is_ascii() || (vowels > 0 && vowels < length))
    } else {
        length >= 2 && core.chars().any(|c| c.is_ascii_digit()) && core.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '/' | '-' | ':'))
    };
    if counts { length } else { 0 }
}

/// What `word` adds to a reading's weight: its [`word_weight`], in
/// hundredths, scaled by how sure the engine was of it when the engine says
/// (Tesseract does). Tesseract reads an upside-down page into words that
/// look almost as good as the right ones, and is unsure of nearly all of
/// them.
fn weighed(word: &Word) -> usize {
    // A confidence is 0 to 100; anything else is taken as not said.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let sure = word.confidence.filter(|confidence| (0.0..=100.0).contains(confidence)).map_or(100, |confidence| confidence as usize);
    word_weight(&word.text) * sure
}

/// How much of a reading reads like a page: the sum of what its words
/// weigh ([`weighed`]), in hundredths of a letter. Two readings of one page,
/// at different turns, are compared by it and the heavier is the way up.
///
/// Measured on 27 drawn pages (prose, all capitals, tables of figures,
/// codes, a page of four words). With Windows' recogniser the page the
/// right way up weighed 1.9 to 58 times what it weighed upside down, except
/// the four-word page (24 letters against 22), and 9 times or more what it
/// weighed on either side. With Tesseract 5.5 it weighed 2 to 50 times what
/// it weighed upside down, except one table of whole numbers that Tesseract
/// read badly the right way up (117 against 153); a page on its side
/// Tesseract reads as well as it reads it upright, one way round.
fn weight(words: &[Word]) -> usize {
    words.iter().map(weighed).sum()
}

/// [`weight`] of the words whose centres lie in the rows from `top` to
/// `bottom`.
fn weight_between(words: &[Word], top: u32, bottom: u32) -> usize {
    words.iter().filter(|word| in_rows(word, top, bottom)).map(weighed).sum()
}

/// Whether `word`'s centre lies in the rows from `top` to `bottom`.
fn in_rows(word: &Word, top: u32, bottom: u32) -> bool {
    // Pixel rows are far inside what an f32 holds exactly.
    #[allow(clippy::cast_precision_loss)]
    let (top, bottom) = (top as f32, bottom as f32);
    let centre = word.top + word.height / 2.0;
    centre >= top && centre < bottom
}

/// The third of the page's height with the most of `words` in it, as rows
/// from and to, or [`None`] when there are no words. Thirds are tried from
/// the top at steps of a sixth, so the busiest part of a page is not cut in
/// two by where a third happens to start.
///
/// The upside-down question is put to this band and not to the page,
/// because it is asked of every page and costs a reading: a third of one
/// here, where the whole page a second time would double the time of every
/// page to catch the rare one fed the wrong way round.
fn busiest_band(words: &[Word], height: u32) -> Option<(u32, u32)> {
    if words.is_empty() {
        return None;
    }
    let third = height.div_ceil(3).max(1);
    (0..5)
        .map(|step| {
            let top = (height / 6 * step).min(height - third.min(height));
            (top, (top + third).min(height))
        })
        .max_by_key(|(top, bottom)| words.iter().filter(|word| in_rows(word, *top, *bottom)).count())
        .filter(|(top, bottom)| bottom > top)
}

/// Whether a reading is too thin to be taken as the way up without looking
/// at the page on its sides: under [`POOR_WEIGHT`] in all, or under
/// [`POOR_WEIGHT_A_WORD`] a word.
///
/// On the measured pages the right way up weighed 2.4 letters a word or
/// more (a table of money) and 24 letters or more in all; read on a side
/// by Windows' recogniser they weighed 1.7 a word at most, and 92 at most. A page of a few words is under the first
/// limit whichever way up it is, and is read at every turn: it is quick to
/// read.
fn reads_poorly(words: &[Word]) -> bool {
    let weight = weight(words);
    weight < POOR_WEIGHT || weight < POOR_WEIGHT_A_WORD * words.len()
}

/// A hundred letters, in [`weight`]'s hundredths.
const POOR_WEIGHT: usize = 100 * 100;
/// Two letters a word.
const POOR_WEIGHT_A_WORD: usize = 2 * 100;

/// `image` no longer than `limit` on its longer side, and what its sizes
/// are to be multiplied by to get back to the image as it was: 1 when it
/// already fits.
#[cfg_attr(any(not(feature = "ocr"), target_arch = "wasm32"), allow(dead_code))]
fn fit(image: &GrayImage, limit: u32) -> (std::borrow::Cow<'_, GrayImage>, f32) {
    let longest = image.width().max(image.height());
    if longest <= limit || limit == 0 {
        return (std::borrow::Cow::Borrowed(image), 1.0);
    }
    let side = |pixels: u32| u32::try_from(u64::from(pixels) * u64::from(limit) / u64::from(longest)).map_or(limit, |side| side.max(1));
    let smaller = image::imageops::resize(image, side(image.width()), side(image.height()), FilterType::Triangle);
    // Pixel sizes are far inside what an f32 holds exactly.
    #[allow(clippy::cast_precision_loss)]
    let back = longest as f32 / limit as f32;
    (std::borrow::Cow::Owned(smaller), back)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use image::Luma;

    use super::*;

    /// A white page with one dark block on it, black at the end the
    /// "text" starts from and gray at the end it runs to.
    fn page(width: u32, height: u32, block: (u32, u32, u32, u32)) -> DynamicImage {
        let (left, top, block_width, block_height) = block;
        DynamicImage::ImageLuma8(GrayImage::from_fn(width, height, |x, y| {
            let inside = (left..left + block_width).contains(&x) && (top..top + block_height).contains(&y);
            Luma([if !inside { 255 } else if x < left + block_width / 2 { 0 } else { 100 }])
        }))
    }

    /// Where the dark pixels of `image` are: left, top, width, height.
    fn block_in(image: &GrayImage) -> Option<(u32, u32, u32, u32)> {
        let dark: Vec<(u32, u32)> = image.enumerate_pixels().filter(|(_, _, level)| level.0[0] < 128).map(|(x, y, _)| (x, y)).collect();
        let (left, right) = (dark.iter().map(|at| at.0).min()?, dark.iter().map(|at| at.0).max()?);
        let (top, bottom) = (dark.iter().map(|at| at.1).min()?, dark.iter().map(|at| at.1).max()?);
        Some((left, top, right - left + 1, bottom - top + 1))
    }

    /// An engine that reads the block as forty good words when it runs
    /// from black on the left to gray on the right, which is how the test
    /// pages are drawn upright, and as rubbish at any other turn. It keeps
    /// the sizes of the images it was given.
    fn engine(given: &RefCell<Vec<(u32, u32)>>) -> impl Fn(&GrayImage) -> Result<Reading, OcrError> + '_ {
        |image| {
            given.borrow_mut().push(image.dimensions());
            let Some((left, top, width, height)) = block_in(image) else {
                return Ok(Reading { words: Vec::new(), skew: 0.0 });
            };
            #[allow(clippy::cast_precision_loss)]
            let at = (left as f32, top as f32, width as f32, height as f32);
            let upright = width > height && image.get_pixel(left, top).0[0] < image.get_pixel(left + width - 1, top).0[0];
            let words = if upright { vec!["words"; 40] } else { vec!["l1", "|", "rn.", "Il", "0O", "t"] };
            Ok(Reading {
                words: words.into_iter().map(|word| Word::new(word.to_owned(), at.0, at.1, at.2, at.3)).collect(),
                skew: 0.0,
            })
        }
    }

    #[test]
    fn a_page_is_read_the_way_up_it_reads_best_and_its_words_stay_on_the_print() {
        // 300 by 200 with a block 100 by 20 near the top left: upright. The
        // same page turned is the same block somewhere else, and wherever
        // it is the words come back on it, their rectangles the size the
        // engine read them at, with the turn of the text.
        let upright = page(300, 200, (30, 40, 100, 20));
        for (turn, rotation, readings) in [(0, 0.0, 2), (1, 90.0, 4), (2, 180.0, 3), (3, 270.0, 4)] {
            let turned = match turn {
                1 => upright.rotate90(),
                2 => upright.rotate180(),
                3 => upright.rotate270(),
                _ => upright.clone(),
            };
            let block = block_in(&turned.to_luma8()).unwrap();
            let given = RefCell::new(Vec::new());
            let text = recognize_with(&turned, &OcrOptions::default(), &engine(&given)).unwrap();
            assert_eq!((text.words.len(), text.rotation), (40, rotation), "turn {turn}");
            let word = &text.words[0];
            assert_eq!((word.width, word.height), (100.0, 20.0), "turn {turn}: as read, along the text and across it");
            #[allow(clippy::cast_precision_loss)]
            let centre = (block.0 as f32 + block.2 as f32 / 2.0, block.1 as f32 + block.3 as f32 / 2.0);
            assert_eq!((word.left + 50.0, word.top + 10.0), centre, "turn {turn}: centred on the block");
            assert_eq!(given.borrow().len(), readings, "turn {turn}: {:?}", given.borrow());

            // Told not to look, it reads once and answers what it got.
            let as_it_lies = OcrOptions {
                detect_orientation: false,
                ..OcrOptions::default()
            };
            let given = RefCell::new(Vec::new());
            let text = recognize_with(&turned, &as_it_lies, &engine(&given)).unwrap();
            assert_eq!((text.words.len(), text.rotation, given.borrow().len()), (if turn == 0 { 40 } else { 6 }, 0.0, 1), "turn {turn}");
        }
    }

    #[test]
    fn the_upside_down_question_is_put_to_a_third_of_the_page() {
        let given = RefCell::new(Vec::new());
        recognize_with(&page(300, 600, (30, 40, 100, 20)), &OcrOptions::default(), &engine(&given)).unwrap();
        assert_eq!(*given.borrow(), [(300, 600), (300, 200)], "the page, then the band its words are in");
        // A blank page is looked at on one side and left at that.
        let given = RefCell::new(Vec::new());
        let blank = recognize_with(&page(300, 600, (0, 0, 0, 0)), &OcrOptions::default(), &engine(&given)).unwrap();
        assert_eq!((blank.words.len(), given.borrow().as_slice()), (0, &[(300, 600), (600, 300)][..]));
    }

    #[test]
    fn a_skew_is_added_to_the_turn_and_errors_and_sizes_are_passed_on() {
        let skewed = |_: &GrayImage| {
            Ok(Reading {
                words: vec![Word::new("words".to_owned(), 10.0, 10.0, 50.0, 10.0); 40],
                skew: -1.5,
            })
        };
        let text = recognize_with(&page(300, 200, (0, 0, 1, 1)), &OcrOptions::default(), &skewed).unwrap();
        assert_eq!(text.rotation, 358.5);

        let failing = |_: &GrayImage| Err(OcrError::NoLanguage { wanted: None });
        assert_eq!(recognize_with(&page(30, 20, (0, 0, 1, 1)), &OcrOptions::default(), &failing), Err(OcrError::NoLanguage { wanted: None }));
        // Nothing to read is not asked of the engine at all.
        assert_eq!(recognize_with(&DynamicImage::new_luma8(0, 0), &OcrOptions::default(), &failing), Ok(PageText::default()));
        let huge = DynamicImage::ImageLuma8(GrayImage::new(20_001, 20_000));
        assert_eq!(
            recognize_with(&huge, &OcrOptions::default(), &failing),
            Err(OcrError::ImageTooLarge {
                width: 20_001,
                height: 20_000
            })
        );
        assert_eq!(OcrError::NoLanguage { wanted: Some("fr-FR".to_owned()) }.to_string(), "the text recogniser has no language to read with (wanted: fr-FR)");
    }

    #[test]
    fn a_word_weighs_its_length_when_it_is_the_kind_a_page_is_made_of() {
        for (word, weight) in [
            ("Thursday,", 8),
            ("(visits)", 6),
            ("PENICILLIN", 10),
            ("12/23/2026", 10),
            ("$1,284.50;", 8),
            ("4:30", 4),
            ("Müller", 6),
            ("кириллица", 9),
            // Too short, no vowel, nothing but vowels, letters and digits
            // mixed, marks inside, and nothing at all.
            ("of", 0),
            ("7", 0),
            ("rn", 0),
            ("Tstl", 0),
            ("aeo", 0),
            ("E11.9", 0),
            ("l1|I", 0),
            ("v'", 0),
            ("---", 0),
            ("", 0),
        ] {
            assert_eq!(word_weight(word), weight, "{word}");
        }
    }

    #[test]
    fn an_image_over_an_engines_limit_is_given_smaller_and_scaled_back() {
        let image = GrayImage::new(400, 100);
        let (same, back) = fit(&image, 400);
        assert_eq!((same.dimensions(), back), ((400, 100), 1.0));
        let (smaller, back) = fit(&image, 100);
        assert_eq!((smaller.dimensions(), back), ((100, 25), 4.0));
    }

    #[cfg(any(not(feature = "ocr"), target_arch = "wasm32"))]
    #[test]
    fn a_build_without_an_engine_says_so_and_reads_nothing() {
        let available = availability();
        assert!(!available.is_available() && available.languages.is_empty());
        assert_eq!(available.unavailable, Some(OcrError::NotAvailable));
        assert_eq!(recognize(&page(30, 20, (0, 0, 1, 1)), &OcrOptions::default()), Err(OcrError::NotAvailable));
    }
}
