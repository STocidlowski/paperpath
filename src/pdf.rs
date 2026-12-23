//! Scanned pages as one PDF: an image per page, each page the size the sheet
//! was.
//!
//! [`pages_to_pdf`] takes pages as a backend or [`crate::capture`] hands them
//! over and writes a PDF 1.4 file; [`pages_to_pdf_with`] takes [`PdfOptions`]
//! as well, and with [`PdfConformance::PdfA2b`] writes a PDF/A-2b file for
//! keeping. Either file is what the scanner saw, for sending or printing, and
//! it is not searchable.
//!
//! [`pages_to_pdf_with_text`] also takes the words on each page and where
//! they are ([`PageText`]), and writes them as invisible text over the image
//! so that a reader can find and select them. Where the words come from is
//! the caller's business; [`searchable_pdf`] gets them from [`crate::ocr`],
//! where this build and this machine have a recogniser. **The text is for
//! finding a document and nothing else**: it is a recogniser's guess, wrong
//! most often in exactly the digits and codes that matter, and nothing should
//! be read out of it as a name, a date, a dose or a number.
//!
//! By default a page is stored as a JPEG at quality
//! [`DEFAULT_JPEG_QUALITY`], because three colour pages at 300 dpi are over
//! 20 MB stored losslessly and that is more than a fax service takes. The
//! rules, which [`PdfCompression`] sets out in full: a page that is already a
//! JPEG goes in as it is, a one-bit page stays as it is, and any other page
//! becomes a JPEG only when that is the smaller of the two.
//! [`PdfCompression::Lossless`] recompresses nothing that it does not have to:
//! a plain PNG (gray or RGB, not interlaced, no palette and no alpha) has its
//! compressed data lifted out and placed in the file unchanged, because a PDF
//! reader undoes the same filtering a PNG reader does.
//!
//! A page's size comes from its resolution: the one given, else the one in
//! its own header, else [`DEFAULT_DPI`]. [`PdfOptions::max_dpi`] stores fewer
//! pixels for a page scanned finer than that and leaves its size alone.
//!
//! The file says what wrote it and nothing else, unless [`PdfInfo`] is filled
//! in.

use std::fmt::{
    self,
    Write as _,
};

use image::{
    DynamicImage,
    GrayImage,
    ImageEncoder as _,
    codecs::png::{
        CompressionType,
        FilterType,
        PngEncoder,
    },
};
use thiserror::Error;

use crate::{
    backend::ScannedPage,
    dpi::header_dpi,
    image_ops,
    ocr::{
        self,
        OcrError,
        OcrOptions,
    },
};

/// The resolution assumed for a page that says none: a letter sheet scanned at
/// this comes out letter-sized.
pub const DEFAULT_DPI: u32 = 300;

/// The JPEG quality [`PdfCompression::default`] stores a page at.
///
/// A 300 dpi colour scan of a printed page is about a tenth of its lossless
/// size at this quality and its print is still clean.
pub const DEFAULT_JPEG_QUALITY: u8 = 80;

/// The lowest JPEG quality a page is stored at; a lower one asked for is
/// raised to this. Below it the print on a scanned form stops being readable,
/// and the file gets little smaller.
pub const MIN_JPEG_QUALITY: u8 = 20;

/// Why a PDF could not be written.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PdfError {
    /// There were no pages.
    #[error("there are no pages to put in a PDF")]
    NoPages,
    /// A page could not be read as an image.
    #[error("page {number} could not be read: {detail}")]
    Page {
        /// The page, counted from 1.
        number: usize,
        /// What the decoder said.
        detail: String,
    },
    /// A page is smaller or larger than [`PdfConformance::PdfA2b`] lets a page
    /// be: a side under 3 points (a twenty-fourth of an inch) or over 14,400
    /// (200 inches). No scanned sheet is either; a wrong resolution can be.
    #[error("page {number} is not a size a PDF/A page may be (3 to 14,400 points a side)")]
    PageSize {
        /// The page, counted from 1.
        number: usize,
    },
}

/// The standard a file is written to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum PdfConformance {
    /// An ordinary PDF 1.4 file, the smallest: for sending, faxing and
    /// printing.
    #[default]
    Plain,
    /// PDF/A-2b (ISO 19005-2, level B): a file for keeping, which says what
    /// it is and carries what a reader years from now needs to show it the
    /// same way.
    ///
    /// The pages and their images are stored exactly as for
    /// [`PdfConformance::Plain`]. The file gains about 1.7 KB:
    ///
    /// * an XMP metadata packet that names the file as PDF/A-2b and repeats
    ///   what [`PdfInfo`] holds;
    /// * a small sRGB colour profile as the file's output intent, which is
    ///   what PDF/A reads gray and RGB images against;
    /// * a file identifier worked out from the file's own bytes, so the same
    ///   pages and options always give the same file.
    ///
    /// Two things differ from a plain file. A character XML cannot carry (a
    /// control character other than a tab or a line end) is left out of
    /// [`PdfInfo`]'s text, and text past 16,000 UTF-16 units is cut there,
    /// so that the information dictionary and the XMP packet say the same.
    /// And a page outside the sizes PDF/A allows is
    /// [`PdfError::PageSize`].
    ///
    /// Level B is about how the file looks. It makes no promise that text
    /// can be taken out of it; the words [`pages_to_pdf_with_text`] adds are
    /// in an embedded font, as the level asks, and promise nothing more.
    PdfA2b,
}

/// How a page's image is stored in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PdfCompression {
    /// Store a page as a JPEG where that makes the file smaller.
    ///
    /// * A page that is already a JPEG is placed as it is: it is never
    ///   compressed lossily a second time. One that cannot be placed (its EXIF
    ///   says it is to be turned, it is in four inks, or it is of a kind a PDF
    ///   reader does not decode) is decoded, turned upright, and stored
    ///   losslessly.
    /// * A one-bit (black and white) PNG is placed as it is. JPEG smears
    ///   its edges, and it is already small.
    /// * Any other page is decoded and encoded as a JPEG: gray stays one
    ///   channel, colour stays RGB, and a page with transparency is put on
    ///   white first. What [`PdfCompression::Lossless`] would have stored is
    ///   worked out too, and the smaller of the two is kept, so a page that is
    ///   mostly blank, or line art, is not made larger or blurred for nothing.
    ///   A page the JPEG encoder refuses (a side over 65,535 pixels) is stored
    ///   losslessly.
    Jpeg {
        /// 1 to 100 as JPEG counts it, held between [`MIN_JPEG_QUALITY`] and
        /// 100.
        quality: u8,
    },
    /// Store every pixel exactly. A JPEG and a plain PNG are placed without
    /// being recompressed; anything else (see [`PdfCompression::Jpeg`] for the
    /// JPEGs that cannot be placed) is decoded, put on white and stored as a
    /// PNG's data. A colour page at 300 dpi is several megabytes.
    Lossless,
}

impl Default for PdfCompression {
    /// [`PdfCompression::Jpeg`] at [`DEFAULT_JPEG_QUALITY`].
    fn default() -> Self {
        Self::Jpeg {
            quality: DEFAULT_JPEG_QUALITY,
        }
    }
}

/// What [`pages_to_pdf_with`] is told beyond the pages.
///
/// More will be added, so it cannot be written out field by field: start from
/// [`PdfOptions::default`] and set what differs.
///
/// ```
/// use paperpath::pdf::{PdfCompression, PdfOptions};
///
/// let mut options = PdfOptions::default();
/// options.compression = PdfCompression::Jpeg { quality: 60 };
/// options.max_dpi = Some(300);
/// options.info.title = Some("Referral".to_owned());
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PdfOptions {
    /// How each page's image is stored. JPEG at [`DEFAULT_JPEG_QUALITY`] by
    /// default.
    pub compression: PdfCompression,
    /// The most pixels to the inch a page is stored with; [`None`], the
    /// default, stores every page as scanned.
    ///
    /// A page scanned finer than this is resampled down to it, whichever
    /// [`PdfCompression`] is chosen: a 600 dpi page under `Some(300)` is
    /// stored with half the pixels each way, a quarter of the data. Its size
    /// on paper does not change. A page that is already a JPEG and a one-bit
    /// page are never resampled, nor is any page at or under the limit. Zero
    /// is read as no limit.
    pub max_dpi: Option<u32>,
    /// What the file says about itself. Nothing but its producer by default.
    pub info: PdfInfo,
    /// The standard the file is written to. An ordinary PDF by default.
    pub conformance: PdfConformance,
}

/// What a PDF says about itself: its document information.
///
/// Every field is empty by default, and then the file names only this crate
/// and its version as its producer. Nothing is ever taken from the pages or
/// from where they were read: what is written here is what the caller put
/// here, and it is readable by anyone the file is sent to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PdfInfo {
    /// The document's title.
    pub title: Option<String>,
    /// Who made the document.
    pub author: Option<String>,
    /// What the document is about.
    pub subject: Option<String>,
    /// Words to find the document by.
    pub keywords: Option<String>,
    /// When the document was made. The caller says when: this crate reads no
    /// clock.
    pub created: Option<PdfDate>,
}

/// A date and time for [`PdfInfo::created`], checked when it is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PdfDate {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    /// Minutes east of UTC.
    offset_minutes: i16,
}

impl PdfDate {
    /// A time in UTC, or [`None`] when it is not a real one: a year past
    /// 9999, a month that is not 1 to 12, a day the month does not have, or
    /// an hour, minute or second out of range (there is no second 60).
    #[must_use]
    pub const fn utc(year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> Option<Self> {
        let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return None,
        };
        if year > 9999 || day == 0 || day > days || hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        Some(Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            offset_minutes: 0,
        })
    }

    /// The same reading of the clock, as local time `minutes` east of UTC
    /// (negative for west: `-300` is five hours behind). [`None`] when that is
    /// a day or more.
    #[must_use]
    pub const fn at_offset(mut self, minutes: i16) -> Option<Self> {
        if minutes.unsigned_abs() >= 24 * 60 {
            return None;
        }
        self.offset_minutes = minutes;
        Some(self)
    }

    /// As a PDF date: `D:20261223093000Z`, or `D:20261223093000-05'00'`.
    fn formatted(self) -> String {
        let Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            offset_minutes,
        } = self;
        let mut text = format!("D:{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}");
        if offset_minutes == 0 {
            text.push('Z');
        } else {
            let (sign, away) = (if offset_minutes < 0 { '-' } else { '+' }, offset_minutes.unsigned_abs());
            // Writing to a String cannot fail.
            let _ = write!(text, "{sign}{:02}'{:02}'", away / 60, away % 60);
        }
        text
    }

    /// As an XMP date: `2026-12-23T09:30:00Z`, or `2026-12-23T09:30:00-05:00`.
    fn xmp(self) -> String {
        let Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            offset_minutes,
        } = self;
        let mut text = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}");
        if offset_minutes == 0 {
            text.push('Z');
        } else {
            let (sign, away) = (if offset_minutes < 0 { '-' } else { '+' }, offset_minutes.unsigned_abs());
            // Writing to a String cannot fail.
            let _ = write!(text, "{sign}{:02}:{:02}", away / 60, away % 60);
        }
        text
    }
}

/// One word on a page and where it is, for [`pages_to_pdf_with_text`].
///
/// The rectangle is in pixels of the page's image as it was given (before
/// [`PdfOptions::max_dpi`] stores it with fewer), from the image's top left
/// corner. A JPEG whose EXIF says to turn it counts as turned: the rectangle
/// is on the picture as it is shown. The numbers are fractions because a
/// recogniser reports fractions, and because mapping a rectangle back from a
/// page that was straightened or made smaller to be read leaves them.
///
/// On a page whose text is turned ([`PageText::rotation`]) the rectangle is
/// the word's box before that turn, placed so that its centre is where the
/// word's centre is in the image: `width` runs the way the word reads and
/// `height` across it.
///
/// `{:?}` shows the length of the text and not the text, which is whatever
/// was on the page.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct Word {
    /// The word. Control characters are left out when it is written.
    pub text: String,
    /// The rectangle's left edge, in pixels from the image's left edge.
    pub left: f32,
    /// The rectangle's top edge, in pixels down from the image's top edge.
    pub top: f32,
    /// How far the word runs, in pixels.
    pub width: f32,
    /// How tall the word is, in pixels.
    pub height: f32,
    /// How sure the recogniser was, from 0 to 100, when it says: Tesseract
    /// does, Windows' recogniser does not. The PDF writer does not read it.
    pub confidence: Option<f32>,
}

impl Word {
    /// A word and its rectangle, with no confidence.
    #[must_use]
    pub const fn new(text: String, left: f32, top: f32, width: f32, height: f32) -> Self {
        Self {
            text,
            left,
            top,
            width,
            height,
            confidence: None,
        }
    }
}

impl fmt::Debug for Word {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Word")
            .field("text", &format_args!("<{} bytes>", self.text.len()))
            .field("left", &self.left)
            .field("top", &self.top)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("confidence", &self.confidence)
            .finish()
    }
}

/// The words on one page, for [`pages_to_pdf_with_text`].
///
/// The words are written in the order they are given, and that is the order
/// a reader copies them out in: whoever recognised the page decides the
/// reading order.
///
/// `{:?}` shows how many words there are and none of them.
#[derive(Clone, Default, PartialEq)]
#[non_exhaustive]
pub struct PageText {
    /// The words, in reading order.
    pub words: Vec<Word>,
    /// How far the text is turned on the image, in degrees clockwise from
    /// reading left to right: 0 for an upright page, a degree or two for one
    /// fed crooked, 180 for one fed upside down. See [`Word`] for what that
    /// makes of each rectangle.
    pub rotation: f32,
}

impl PageText {
    /// Upright text.
    #[must_use]
    pub const fn new(words: Vec<Word>) -> Self {
        Self { words, rotation: 0.0 }
    }
}

impl fmt::Debug for PageText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageText")
            .field("words", &format_args!("<{} words>", self.words.len()))
            .field("rotation", &self.rotation)
            .finish()
    }
}

/// One image, ready to be a PDF image object.
struct Embedded {
    width: u32,
    height: u32,
    /// `/DeviceGray` or `/DeviceRGB`.
    colour_space: &'static str,
    bits: u8,
    /// The filter and, for a PNG, the parameters that undo its row filters.
    filter: String,
    data: Vec<u8>,
}

/// A page's image and the size of the sheet it is stretched over.
struct Placed {
    image: Embedded,
    /// The page as it arrived, in pixels: with `dpi`, the sheet's size. The
    /// image may hold fewer ([`PdfOptions::max_dpi`]).
    source: (u32, u32),
    dpi: u32,
    /// The operators that write the page's words, when it has any.
    text: Option<String>,
}

/// Write `pages` as one PDF, in order, with [`PdfOptions::default`]: JPEG at
/// [`DEFAULT_JPEG_QUALITY`] where that is smaller.
///
/// # Errors
/// [`PdfError::NoPages`] for an empty slice, and [`PdfError::Page`] for a page
/// that is not an image this crate reads.
pub fn pages_to_pdf(pages: &[ScannedPage]) -> Result<Vec<u8>, PdfError> {
    pages_to_pdf_with(pages, &PdfOptions::default())
}

/// Write `pages` as one PDF, in order, stored and described as `options` say.
///
/// # Errors
/// [`PdfError::NoPages`] for an empty slice, and [`PdfError::Page`] for a page
/// that is not an image this crate reads.
pub fn pages_to_pdf_with(pages: &[ScannedPage], options: &PdfOptions) -> Result<Vec<u8>, PdfError> {
    pages_to_pdf_with_text(pages, &[], options)
}

/// Write `pages` as one PDF as [`pages_to_pdf_with`] does, with each page's
/// words as invisible text over its image, so that a reader can search the
/// file and select what it finds.
///
/// `texts` runs alongside `pages`: the first is the first page's. A page
/// whose entry is [`None`], or missing because `texts` is the shorter, or
/// holds no word that can be written, is stored exactly as
/// [`pages_to_pdf_with`] stores it; entries past the last page are ignored.
/// When no page has text the file is byte for byte the one
/// [`pages_to_pdf_with`] writes.
///
/// A word is skipped when it is empty, or when its rectangle has no size or
/// is not made of real numbers. Any script goes in. The text is written in
/// 16-bit codes, so a character outside Unicode's first 65,536 is given a
/// code of its own, of which a file has 2,048: one past that many different
/// ones is left out.
///
/// What it costs: about 3.4 KB once in a file that has text (the font: an
/// empty glyph, 572 bytes, and the maps that send every character to it and
/// back to itself), and each page's words, compressed: about 13 bytes a
/// word, 4.7 KB for a page of 350.
/// The text is drawn in rendering mode 3, which paints nothing. The font is
/// embedded, which is what [`PdfConformance::PdfA2b`] asks of it.
///
/// The text is for search. See the module's note on what it must not be used
/// for.
///
/// # Errors
/// As [`pages_to_pdf_with`]. No text is an error.
pub fn pages_to_pdf_with_text(pages: &[ScannedPage], texts: &[Option<PageText>], options: &PdfOptions) -> Result<Vec<u8>, PdfError> {
    if pages.is_empty() {
        return Err(PdfError::NoPages);
    }
    let mut placed = Vec::with_capacity(pages.len());
    // The characters past the first 65,536 that the words use: see `code_of`.
    let mut astral = Vec::new();
    for (index, page) in pages.iter().enumerate() {
        let dpi = page
            .delivered_dpi
            .or_else(|| header_dpi(&page.bytes))
            .filter(|dpi| *dpi > 0)
            .unwrap_or(DEFAULT_DPI);
        let (image, source) = embed(&page.bytes, dpi, options).map_err(|detail| PdfError::Page {
            number: index + 1,
            detail,
        })?;
        if options.conformance == PdfConformance::PdfA2b {
            let allowed = |pixels: u32| (PDFA_MIN_SIDE..=PDFA_MAX_SIDE).contains(&(f64::from(pixels) * 72.0 / f64::from(dpi)));
            if !(allowed(source.0) && allowed(source.1)) {
                return Err(PdfError::PageSize { number: index + 1 });
            }
        }
        let text = texts.get(index).and_then(Option::as_ref).and_then(|text| text_operators(text, source, dpi, &mut astral));
        placed.push(Placed { image, source, dpi, text });
    }
    Ok(write(&placed, &astral, &options.info, options.conformance))
}

/// What became of one page's text in [`searchable_pdf`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PageSearch {
    /// The page was read and its words are in the file: it can be searched.
    Searchable {
        /// How many words were found.
        words: usize,
    },
    /// The page was read and no words were found on it: a blank side, a
    /// picture, or print the recogniser could make nothing of.
    NoWords,
    /// The page was not read, and is in the file as its image alone.
    NotRead(OcrError),
}

/// A PDF from [`searchable_pdf`], and what was done for each page.
///
/// `{:?}` shows the file's size and not the file, which holds the pages.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SearchablePdf {
    /// The file.
    pub pdf: Vec<u8>,
    /// For each page in order, whether its text is in the file.
    pub pages: Vec<PageSearch>,
}

impl fmt::Debug for SearchablePdf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SearchablePdf")
            .field("pdf", &format_args!("<{} bytes>", self.pdf.len()))
            .field("pages", &self.pages)
            .finish()
    }
}

impl SearchablePdf {
    /// How many pages have their words in the file.
    #[must_use]
    pub fn searchable_pages(&self) -> usize {
        self.pages.iter().filter(|page| matches!(page, PageSearch::Searchable { .. })).count()
    }
}

/// Write `pages` as one PDF as [`pages_to_pdf_with`] does, reading each page's
/// words with [`ocr::recognize`] and writing them as
/// [`pages_to_pdf_with_text`] does.
///
/// **Recognition never fails the file.** A page that cannot be read (no
/// recogniser in this build or on this machine, no language, a recogniser
/// that failed or ran out of time) is written as its image, exactly as
/// [`pages_to_pdf_with`] writes it, and [`SearchablePdf::pages`] says so with
/// the reason, for the application to tell whoever is waiting. When there is
/// nothing to read with at all, the first page finds that out and the rest
/// are not tried.
///
/// It blocks for as long as reading every page takes: see
/// [`ocr::recognize`]. The text is for search only; see the module's note.
///
/// # Errors
/// As [`pages_to_pdf_with`].
pub fn searchable_pdf(pages: &[ScannedPage], options: &PdfOptions, recognition: &OcrOptions) -> Result<SearchablePdf, PdfError> {
    searchable_pdf_by(pages, options, &|image| ocr::recognize(image, recognition))
}

/// [`searchable_pdf`] over any recogniser.
fn searchable_pdf_by(pages: &[ScannedPage], options: &PdfOptions, recognize: &dyn Fn(&DynamicImage) -> Result<PageText, OcrError>) -> Result<SearchablePdf, PdfError> {
    let mut texts = Vec::with_capacity(pages.len());
    let mut outcomes = Vec::with_capacity(pages.len());
    // Set once there is found to be nothing to read with.
    let mut nothing_to_read_with: Option<OcrError> = None;
    for page in pages {
        let read = match &nothing_to_read_with {
            Some(reason) => Err(reason.clone()),
            None => decode_as_placed(&page.bytes)
                .map_err(|error| OcrError::Failed {
                    detail: format!("the page could not be decoded: {error}"),
                })
                .and_then(|decoded| recognize(&decoded)),
        };
        let (text, outcome) = match read {
            Ok(text) if text.words.is_empty() => (None, PageSearch::NoWords),
            Ok(text) => {
                let words = text.words.len();
                (Some(text), PageSearch::Searchable { words })
            }
            Err(error) => {
                if matches!(error, OcrError::NotAvailable | OcrError::EngineMissing { .. } | OcrError::NoLanguage { .. }) {
                    nothing_to_read_with = Some(error.clone());
                }
                (None, PageSearch::NotRead(error))
            }
        };
        texts.push(text);
        outcomes.push(outcome);
    }
    let pdf = pages_to_pdf_with_text(pages, &texts, options)?;
    Ok(SearchablePdf { pdf, pages: outcomes })
}

/// A page decoded the way up [`embed`] places it, which is the frame its
/// words' rectangles must be in: a JPEG whose EXIF says to turn it is
/// turned, and nothing else is.
fn decode_as_placed(bytes: &[u8]) -> Result<DynamicImage, image_ops::ImageOpError> {
    let is_jpeg = bytes.starts_with(&[0xFF, 0xD8]);
    if is_jpeg && image_ops::probe(bytes).is_ok_and(|probe| probe.exif_transformed) {
        image_ops::decode_oriented(bytes).map(|oriented| oriented.image)
    } else {
        image_ops::decode(bytes)
    }
}

/// Turn one page's bytes into an image object's data, and say how many pixels
/// the page arrived with.
fn embed(bytes: &[u8], dpi: u32, options: &PdfOptions) -> Result<(Embedded, (u32, u32)), String> {
    let is_jpeg = bytes.starts_with(&[0xFF, 0xD8]);
    // A camera stores a picture as its sensor lies and says in EXIF which way
    // up it was held. A PDF reader does not read EXIF, so such a JPEG placed
    // as it is would lie on its side: it is decoded and turned instead.
    let turned = is_jpeg && image_ops::probe(bytes).is_ok_and(|probe| probe.exif_transformed);
    if !turned && let Some(jpeg) = jpeg_as_it_is(bytes) {
        let source = (jpeg.width, jpeg.height);
        return Ok((jpeg, source));
    }
    let limit = options.max_dpi.filter(|limit| *limit > 0 && dpi > *limit);
    let quality = match options.compression {
        PdfCompression::Jpeg { quality } => Some(quality.clamp(MIN_JPEG_QUALITY, 100)),
        PdfCompression::Lossless => None,
    };
    // A one-bit page is placed as it is whatever was asked for, and so is a
    // plain PNG when nothing was asked of it.
    let plain = match png_as_it_is(bytes) {
        Some(png) if png.bits == 1 || (quality.is_none() && limit.is_none()) => {
            let source = (png.width, png.height);
            return Ok((png, source));
        }
        other => other,
    };
    // A JPEG that could not be placed (four inks, a frame a PDF reader does
    // not decode, a picture to be turned) has been through one lossy encode
    // already. It is not given a second, by JPEG or by resampling.
    let (quality, limit) = if is_jpeg { (None, None) } else { (quality, limit) };

    let decoded = if turned {
        image_ops::decode_oriented(bytes).map(|oriented| oriented.image)
    } else {
        image_ops::decode(bytes)
    }
    .map_err(|error| error.to_string())?;
    let source = (decoded.width(), decoded.height());
    let flat = image_ops::flatten_on_white(&decoded);
    drop(decoded);
    // A plain PNG keeps the channels it came with. Anything else is looked
    // at: a palette or an alpha channel says nothing of whether there is
    // colour on the page.
    let colour = if plain.is_some() { flat.color().has_color() } else { image_ops::has_colour(&flat) };
    let mut pixels = if colour {
        DynamicImage::ImageRgb8(flat.into_rgb8())
    } else {
        DynamicImage::ImageLuma8(flat.into_luma8())
    };
    if let Some(limit) = limit {
        let scaled = |pixels: u32| {
            let scaled = (u64::from(pixels) * u64::from(limit)).div_ceil(u64::from(dpi));
            u32::try_from(scaled).unwrap_or(pixels).max(1)
        };
        pixels = image_ops::resize_to(&pixels, scaled(source.0), scaled(source.1));
    }
    // What lossless storage costs: the page's own data when it can be placed
    // as it is, and a PNG of the pixels otherwise.
    let lossless = match plain {
        Some(png) if limit.is_none() => png,
        _ => {
            let png = image_ops::encode_png(&pixels).map_err(|error| error.to_string())?;
            png_as_it_is(&png).ok_or_else(|| "the page could not be re-encoded".to_owned())?
        }
    };
    let Some(quality) = quality else {
        return Ok((lossless, source));
    };
    // The JPEG is there to save space: when it saves none, or the encoder
    // refuses the page, the page is stored losslessly and is not failed.
    let jpeg = match image_ops::encode_jpeg(&pixels, quality) {
        Ok(jpeg) => jpeg_as_it_is(&jpeg).filter(|jpeg| jpeg.data.len() < lossless.data.len()),
        Err(error) => {
            log::warn!("paperpath: a PDF page is stored losslessly because the JPEG encode failed: {error}");
            None
        }
    };
    Ok((jpeg.unwrap_or(lossless), source))
}

/// A baseline, extended sequential or progressive JPEG in gray or RGB, placed
/// whole.
///
/// Those three (frame markers 0xC0, 0xC1 and 0xC2, all Huffman coded) are
/// what a PDF reader's JPEG filter is specified to read: baseline since the
/// first PDF, progressive since PDF 1.3. A lossless, hierarchical or
/// arithmetic-coded frame answers [`None`] and takes the decode path.
///
/// The frame header is read for the size and the number of components. Four
/// components (CMYK, as some cameras and print tools write) answer [`None`]
/// and take the decode path, because a reader needs to be told how such a
/// file's inks are stored and the file does not say reliably.
fn jpeg_as_it_is(bytes: &[u8]) -> Option<Embedded> {
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut at = 2_usize;
    loop {
        // A marker: 0xFF, then its code; fill bytes of 0xFF may come first.
        while *bytes.get(at)? == 0xFF && *bytes.get(at + 1)? == 0xFF {
            at += 1;
        }
        if *bytes.get(at)? != 0xFF {
            return None;
        }
        let marker = *bytes.get(at + 1)?;
        at += 2;
        // Markers with no length.
        if matches!(marker, 0x01 | 0xD0..=0xD8) {
            continue;
        }
        let length = usize::from(u16::from_be_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]));
        // Every other start of frame; 0xC4 (tables), 0xC8 (reserved) and 0xCC
        // (arithmetic conditioning) are in the range and are not frames.
        if matches!(marker, 0xC3..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            return None;
        }
        if matches!(marker, 0xC0..=0xC2) {
            let precision = *bytes.get(at + 2)?;
            let height = u32::from(u16::from_be_bytes([*bytes.get(at + 3)?, *bytes.get(at + 4)?]));
            let width = u32::from(u16::from_be_bytes([*bytes.get(at + 5)?, *bytes.get(at + 6)?]));
            let colour_space = match *bytes.get(at + 7)? {
                1 => "/DeviceGray",
                3 => "/DeviceRGB",
                _ => return None,
            };
            if precision != 8 || width == 0 || height == 0 {
                return None;
            }
            return Some(Embedded {
                width,
                height,
                colour_space,
                bits: 8,
                filter: "/Filter /DCTDecode".to_owned(),
                data: bytes.to_vec(),
            });
        }
        // Start of scan or end of image before any frame: not a file to place.
        if matches!(marker, 0xDA | 0xD9) || length < 2 {
            return None;
        }
        at += length;
    }
}

/// A plain PNG's compressed rows, placed whole with the parameters that tell
/// a PDF reader to undo PNG's row filters.
///
/// Plain: gray or RGB, 1 to 8 bits a sample, not interlaced. A palette, an
/// alpha channel, one colour marked as transparent (`tRNS`), 16-bit samples
/// and interlacing answer [`None`].
fn png_as_it_is(bytes: &[u8]) -> Option<Embedded> {
    const SIGNATURE: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut rest = bytes.strip_prefix(SIGNATURE)?;
    let mut header: Option<(u32, u32, u8, u8)> = None;
    let mut data = Vec::new();
    loop {
        let length = usize::try_from(u32::from_be_bytes(rest.get(..4)?.try_into().ok()?)).ok()?;
        let kind = rest.get(4..8)?;
        let body = rest.get(8..8 + length)?;
        match kind {
            b"IHDR" => {
                let width = u32::from_be_bytes(body.get(..4)?.try_into().ok()?);
                let height = u32::from_be_bytes(body.get(4..8)?.try_into().ok()?);
                let (bits, colour, interlace) = (*body.get(8)?, *body.get(9)?, *body.get(12)?);
                let channels = match colour {
                    0 => 1,
                    2 => 3,
                    _ => return None,
                };
                if interlace != 0 || bits > 8 || width == 0 || height == 0 || (channels == 3 && bits != 8) {
                    return None;
                }
                header = Some((width, height, bits, channels));
            }
            b"tRNS" => return None,
            b"IDAT" => data.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        // Past the body and its four-byte check.
        rest = rest.get(8 + length + 4..)?;
    }
    let (width, height, bits, channels) = header?;
    if data.is_empty() {
        return None;
    }
    Some(Embedded {
        width,
        height,
        colour_space: if channels == 1 { "/DeviceGray" } else { "/DeviceRGB" },
        bits,
        filter: format!(
            "/Filter /FlateDecode /DecodeParms << /Predictor 15 /Colors {channels} /BitsPerComponent {bits} /Columns {width} >>"
        ),
        data,
    })
}

/// The font every text layer is written in: a TrueType font of 572 bytes
/// with one glyph that draws nothing and is half as wide as it is tall.
///
/// It is `tessdata/pdf.ttf` (`GlyphLessFont`) from Tesseract OCR,
/// <https://github.com/tesseract-ocr/tesseract/blob/main/tessdata/pdf.ttf>,
/// unchanged (SHA-256
/// `c7845420925a23d88ed830a63957b8af85a66a8daf8d9fc90e843673b2ef1a59`), which
/// is what Tesseract's own PDF output embeds. Tesseract is licensed under the
/// Apache License, Version 2.0; the same bytes are in its `src/api/pdf_ttf.h`
/// under the header "(C) Copyright 2020, Google Inc. Licensed under the
/// Apache License, Version 2.0". That licence allows redistribution inside
/// this crate under either of its own; a copy of it is this crate's
/// `LICENSE-APACHE`, the README's licence section says where the font came
/// from, and Tesseract has no NOTICE file to carry.
///
/// Why a font at all: PDF has no text without one, and PDF/A wants it
/// embedded. Why this one: every character is sent to its one empty glyph
/// ([`cid_to_gid_map`]), so a few hundred bytes serve every script, and its
/// advance of half an em is what [`text_operators`] stretches to a word's
/// width.
const GLYPHLESS_FONT: &[u8; 572] = b"\
        \x00\x01\x00\x00\x00\x0a\x00\x80\x00\x03\x00\x20\x4f\x53\x2f\x32\x56\xde\xc8\x94\x00\x00\x01\x28\
        \x00\x00\x00\x60\x63\x6d\x61\x70\x00\x0a\x00\x34\x00\x00\x01\x90\x00\x00\x00\x1e\x67\x6c\x79\x66\
        \x15\x22\x41\x24\x00\x00\x01\xb8\x00\x00\x00\x18\x68\x65\x61\x64\x0b\x78\xf1\x65\x00\x00\x00\xac\
        \x00\x00\x00\x36\x68\x68\x65\x61\x0c\x02\x04\x02\x00\x00\x00\xe4\x00\x00\x00\x24\x68\x6d\x74\x78\
        \x04\x00\x00\x00\x00\x00\x01\x88\x00\x00\x00\x08\x6c\x6f\x63\x61\x00\x0c\x00\x00\x00\x00\x01\xb0\
        \x00\x00\x00\x06\x6d\x61\x78\x70\x00\x04\x00\x05\x00\x00\x01\x08\x00\x00\x00\x20\x6e\x61\x6d\x65\
        \xf2\xeb\x16\xda\x00\x00\x01\xd0\x00\x00\x00\x4b\x70\x6f\x73\x74\x00\x01\x00\x01\x00\x00\x02\x1c\
        \x00\x00\x00\x20\x00\x01\x00\x00\x00\x01\x00\x00\xb0\x94\x71\x10\x5f\x0f\x3c\xf5\x04\x07\x08\x00\
        \x00\x00\x00\x00\xcf\x9a\xfc\x6e\x00\x00\x00\x00\xd4\xc3\xa7\xf2\x00\x00\x00\x00\x04\x00\x08\x00\
        \x00\x00\x00\x10\x00\x02\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x08\x00\xff\xff\x00\x00\x04\x00\
        \x00\x00\x00\x00\x04\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\
        \x00\x01\x00\x00\x00\x02\x00\x04\x00\x01\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\
        \x00\x00\x00\x00\x00\x00\x00\x00\x00\x03\x00\x00\x01\x90\x00\x05\x00\x00\x00\x00\x00\x00\x00\x00\
        \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x05\x00\x01\x00\x01\x00\x00\x00\
        \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x47\x4f\x4f\x47\x00\x40\
        \x00\x00\x00\x00\x00\x01\xff\xff\x00\x00\x00\x01\x00\x01\x80\x00\x00\x00\x00\x00\x00\x00\x00\x00\
        \x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x04\x00\x00\x00\x00\x00\x00\x02\x00\x01\x00\x00\
        \x00\x00\x00\x14\x00\x03\x00\x00\x00\x00\x00\x14\x00\x06\x00\x0a\x00\x00\x00\x00\x00\x00\x00\x00\
        \x00\x00\x00\x00\x00\x0c\x00\x00\x00\x01\x00\x00\x00\x00\x04\x00\x08\x00\x00\x03\x00\x00\x31\x21\
        \x11\x21\x04\x00\xfc\x00\x08\x00\x00\x00\x00\x03\x00\x2a\x00\x00\x00\x03\x00\x00\x00\x05\x00\x16\
        \x00\x00\x00\x01\x00\x00\x00\x00\x00\x05\x00\x0b\x00\x16\x00\x03\x00\x01\x04\x09\x00\x05\x00\x16\
        \x00\x00\x00\x56\x00\x65\x00\x72\x00\x73\x00\x69\x00\x6f\x00\x6e\x00\x20\x00\x31\x00\x2e\x00\x30\
        \x56\x65\x72\x73\x69\x6f\x6e\x20\x31\x2e\x30\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\
        \x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";

/// Six objects make the font: see [`font_objects`].
const FONT_OBJECTS: usize = 6;

/// The glyphless font's advance, in thousandths of its size: the `/DW` of
/// the font dictionary, and what the font's own `hmtx` table says (1024 of
/// 2048 units).
const GLYPH_ADVANCE: u16 = 500;

/// The most characters one word is written with; the rest of a longer one is
/// left out. Nothing a recogniser calls a word is near it, and it keeps a
/// string inside the length PDF/A allows.
const MAX_WORD_CODES: usize = 4_000;

/// `bytes` as a stream's dictionary entries and data, deflated.
///
/// This crate has a deflate encoder only inside its PNG encoder, so the bytes
/// are encoded as one row of a gray PNG and that PNG's compressed data is
/// lifted out, as [`png_as_it_is`] lifts a page's. The entries tell a reader
/// to undo PNG's row filter (here "none", one byte before the row), after
/// which it has exactly `bytes`. [`None`] when the encoder refuses, and then
/// the caller stores the bytes as they are.
fn deflated(bytes: &[u8]) -> Option<(String, Vec<u8>)> {
    let width = u32::try_from(bytes.len()).ok().filter(|width| *width > 0)?;
    let row = GrayImage::from_raw(width, 1, bytes.to_vec())?;
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Default, FilterType::NoFilter)
        .write_image(row.as_raw(), width, 1, image::ExtendedColorType::L8)
        .ok()?;
    let lifted = png_as_it_is(&png)?;
    Some((format!("{} /Length {}", lifted.filter, lifted.data.len()), lifted.data))
}

/// A stream object's dictionary and data for `bytes`, deflated when that can
/// be done, with `entries` first in the dictionary.
fn stream_object(entries: &str, bytes: &[u8]) -> (String, Vec<u8>) {
    match deflated(bytes) {
        Some((filter, data)) => (format!("<< {entries}{filter} >>"), data),
        None => (format!("<< {entries}/Length {} >>", bytes.len()), bytes.to_vec()),
    }
}

/// The map from character to glyph: every one of the 65,536 codes to glyph
/// 1, two bytes each. Glyph 1 and not 0 because Acrobat would not copy text
/// set in glyph 0, as the notes in Tesseract's `pdfrenderer.cpp` record.
fn cid_to_gid_map() -> Vec<u8> {
    [0, 1].repeat(1 << 16)
}

/// The first of the codes given to characters that do not fit in sixteen
/// bits, and how many there are: the 2,048 that Unicode keeps for the halves
/// of surrogate pairs, which no character has for its own.
const ASTRAL_CODES: u16 = 0xD800;
const ASTRAL_CODE_COUNT: usize = 0x800;

/// The two-byte code `c` is written as, or [`None`] when there is none left
/// for it.
///
/// A character in Unicode's first 65,536 is its own code. Any other is
/// given the next free one from [`ASTRAL_CODES`], kept in `astral` in the
/// order they were first met, and [`to_unicode_map`] says which character
/// each stands for. Tesseract writes such a character as its two UTF-16
/// halves, each a code that maps to itself; of three readers tried, only
/// one put the halves back together.
fn code_of(c: char, astral: &mut Vec<char>) -> Option<u16> {
    if let Ok(code) = u16::try_from(u32::from(c)) {
        return Some(code);
    }
    let index = astral.iter().position(|known| *known == c).or_else(|| {
        (astral.len() < ASTRAL_CODE_COUNT).then(|| {
            astral.push(c);
            astral.len() - 1
        })
    })?;
    u16::try_from(index).ok().map(|index| ASTRAL_CODES + index)
}

/// The map from code back to character, which is what makes the text
/// searchable: a code is the character it stands for, and each code handed
/// out by [`code_of`] is the character in `astral` it was handed out for,
/// written as UTF-16.
///
/// One range a high byte, because a range may only count up in its last
/// byte (ISO 32000-1, 9.10.3), in blocks of at most a hundred.
fn to_unicode_map(astral: &[char]) -> String {
    let mut out = String::from(concat!(
        "/CIDInit /ProcSet findresource begin\n",
        "12 dict begin\n",
        "begincmap\n",
        "/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n",
        "/CMapName /Adobe-Identity-UCS def\n",
        "/CMapType 2 def\n",
        "1 begincodespacerange\n",
        "<0000> <FFFF>\n",
        "endcodespacerange\n",
    ));
    // Writing to a String cannot fail.
    let own: Vec<u16> = (0..=0xFF).filter(|high| !(0xD8..=0xDF).contains(high)).collect();
    for block in own.chunks(100) {
        let _ = writeln!(out, "{} beginbfrange", block.len());
        for high in block {
            let _ = writeln!(out, "<{high:02X}00> <{high:02X}FF> <{high:02X}00>");
        }
        out.push_str("endbfrange\n");
    }
    let mut code = ASTRAL_CODES;
    for block in astral.chunks(100) {
        let _ = writeln!(out, "{} beginbfchar", block.len());
        for c in block {
            let _ = write!(out, "<{code:04X}> <");
            for unit in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(out, "{unit:04X}");
            }
            out.push_str(">\n");
            code = code.saturating_add(1);
        }
        out.push_str("endbfchar\n");
    }
    out.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    out
}

/// A number for a content stream, to at most `places` places: no zeros
/// are written after the last digit that says something, and nothing is
/// "-0".
fn number(value: f64, places: usize) -> String {
    let text = format!("{value:.places$}");
    let text = if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.') } else { &text };
    if matches!(text, "-0" | "") { "0".to_owned() } else { text.to_owned() }
}

/// The operators that write `text`'s words over a page of `source` pixels
/// at `dpi`, or [`None`] when no word can be written.
///
/// Each word is one line: its size (when that changes), how far it is
/// stretched, where it starts, and its characters as hexadecimal codes
/// ([`code_of`]), so that nothing in a word needs escaping. The font's glyph is half as wide as
/// the font is tall and stands on the baseline, so a word set at the size of
/// its rectangle's height, from the rectangle's bottom left corner, is
/// stretched (`Tz`) until its characters are as wide as the rectangle: what
/// a reader highlights is then the rectangle. A space follows every word but
/// the last, outside the rectangle, for readers that copy text as it is
/// written and do not work spaces out from positions.
///
/// Pixels become points by the page's resolution and not by the stored
/// image's size, so a page stored smaller ([`PdfOptions::max_dpi`]) has its
/// words in the same places. The page's origin is its bottom left corner, so
/// heights are measured down from the top.
fn text_operators(text: &PageText, source: (u32, u32), dpi: u32, astral: &mut Vec<char>) -> Option<String> {
    let scale = 72.0 / f64::from(dpi);
    let page_height = f64::from(source.1) * scale;
    let rotation = if text.rotation.is_finite() { f64::from(text.rotation) } else { 0.0 };
    // The way the words read, and the way their tops point, on a page whose
    // y runs up: clockwise on the image is clockwise here.
    let (sin, cos) = rotation.to_radians().sin_cos();
    let matrix = if rotation == 0.0 {
        "1 0 0 1".to_owned()
    } else {
        format!("{0} {1} {2} {0}", number(cos, 5), number(-sin, 5), number(sin, 5))
    };

    let mut out = String::new();
    let mut size_set = String::new();
    let mut words = text
        .words
        .iter()
        .filter_map(|word| {
            let real = [word.left, word.top, word.width, word.height].iter().all(|value| value.is_finite());
            if !(real && word.width > 0.0 && word.height > 0.0) {
                return None;
            }
            let codes: Vec<u16> = word.text.chars().filter(|c| !c.is_control()).filter_map(|c| code_of(c, astral)).take(MAX_WORD_CODES).collect();
            (!codes.is_empty()).then_some((word, codes))
        })
        .peekable();
    while let Some((word, codes)) = words.next() {
        let (width, height) = (f64::from(word.width) * scale, f64::from(word.height) * scale);
        let centre_x = (f64::from(word.left) + f64::from(word.width) / 2.0) * scale;
        let centre_y = page_height - (f64::from(word.top) + f64::from(word.height) / 2.0) * scale;
        // From the centre, half the width back along the reading direction
        // and half the height down from the tops' direction.
        let start_x = centre_x - width / 2.0 * cos - height / 2.0 * sin;
        let start_y = centre_y + width / 2.0 * sin - height / 2.0 * cos;
        let size = number(height, 2);
        // A rectangle under a two-hundredth of a point tall has no size left.
        if size == "0" {
            continue;
        }
        let Ok(count) = u32::try_from(codes.len()) else {
            continue;
        };
        let natural = f64::from(count) * height * f64::from(GLYPH_ADVANCE) / 1000.0;
        // Writing to a String cannot fail.
        if size != size_set {
            let _ = write!(out, "/F1 {size} Tf ");
            size_set = size;
        }
        let _ = write!(out, "{} Tz {matrix} {} {} Tm <", number(100.0 * width / natural, 2), number(start_x, 2), number(start_y, 2));
        for code in codes {
            let _ = write!(out, "{code:04X}");
        }
        out.push_str(if words.peek().is_some() { "0020> Tj\n" } else { "> Tj\n" });
    }
    (!out.is_empty()).then(|| format!("BT\n3 Tr\n{out}ET"))
}

/// A length in PDF points (1/72 in) for `pixels` at `dpi`, to two places.
fn points(pixels: u32, dpi: u32) -> String {
    let value = f64::from(pixels) * 72.0 / f64::from(dpi);
    format!("{value:.2}")
}

/// `text` as a PDF string object.
///
/// Printable ASCII is written between parentheses, with a backslash before a
/// backslash and before either parenthesis. Anything else (an accent, a line
/// break) is written as hexadecimal UTF-16, big end first, after the byte
/// order mark that tells a reader it is not the one-byte encoding.
fn pdf_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    if text.chars().all(|c| c == ' ' || c.is_ascii_graphic()) {
        out.push('(');
        for c in text.chars() {
            if matches!(c, '\\' | '(' | ')') {
                out.push('\\');
            }
            out.push(c);
        }
        out.push(')');
    } else {
        out.push_str("<FEFF");
        for unit in text.encode_utf16() {
            // Writing to a String cannot fail.
            let _ = write!(out, "{unit:04X}");
        }
        out.push('>');
    }
    out
}

/// What every file names as its producer.
const PRODUCER: &str = concat!("paperpath ", env!("CARGO_PKG_VERSION"));

/// The sides a PDF/A-2 page may have, in points (ISO 19005-2, 6.1.13).
const PDFA_MIN_SIDE: f64 = 3.0;
const PDFA_MAX_SIDE: f64 = 14_400.0;

/// The most UTF-16 units of text a PDF/A file is given in one string: under
/// the 32,767 bytes PDF/A-2 allows a string (ISO 19005-2, 6.1.13), which
/// UTF-16 with its byte order mark reaches at 16,382 units.
const PDFA_MAX_TEXT_UNITS: usize = 16_000;

/// The colour profile a PDF/A file names as its output intent: sRGB, as
/// small as a profile gets (456 bytes; ICC version 2.1, a display profile).
///
/// It is `sRGB-v2-micro.icc` from Compact ICC Profiles by Clinton Ingram,
/// <https://github.com/saucecontrol/Compact-ICC-Profiles>, unchanged
/// (`profiles/sRGB-v2-micro.icc`, SHA-256 `0a8a33ae…dbacda7a`). The
/// profiles there are released under CC0 1.0 Universal, a public-domain
/// dedication with no notice to carry, and the profile's own copyright tag
/// reads "CC0"; so it may be redistributed under this crate's licences.
///
/// One RGB profile serves every file. PDF/A-2 lets `DeviceRGB` be used when
/// the output intent's profile is an RGB one, and `DeviceGray` when there is
/// any output intent at all (ISO 19005-2, 6.2.4.3), so a file of gray pages,
/// colour pages or both is covered by this one.
const SRGB_PROFILE: &[u8; 456] = b"\
        \x00\x00\x01\xc8\x6c\x63\x6d\x73\x02\x10\x00\x00\x6d\x6e\x74\x72\x52\x47\x42\x20\x58\x59\x5a\x20\
        \x07\xe2\x00\x03\x00\x14\x00\x09\x00\x0e\x00\x1d\x61\x63\x73\x70\x4d\x53\x46\x54\x00\x00\x00\x00\
        \x73\x61\x77\x73\x63\x74\x72\x6c\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xf6\xd6\
        \x00\x01\x00\x00\x00\x00\xd3\x2d\x68\x61\x6e\x64\x9d\x91\x00\x3d\x40\x80\xb0\x3d\x40\x74\x2c\x81\
        \x9e\xa5\x22\x8e\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\
        \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x09\x64\x65\x73\x63\x00\x00\x00\xf0\x00\x00\x00\x5f\
        \x63\x70\x72\x74\x00\x00\x01\x0c\x00\x00\x00\x0c\x77\x74\x70\x74\x00\x00\x01\x18\x00\x00\x00\x14\
        \x72\x58\x59\x5a\x00\x00\x01\x2c\x00\x00\x00\x14\x67\x58\x59\x5a\x00\x00\x01\x40\x00\x00\x00\x14\
        \x62\x58\x59\x5a\x00\x00\x01\x54\x00\x00\x00\x14\x72\x54\x52\x43\x00\x00\x01\x68\x00\x00\x00\x60\
        \x67\x54\x52\x43\x00\x00\x01\x68\x00\x00\x00\x60\x62\x54\x52\x43\x00\x00\x01\x68\x00\x00\x00\x60\
        \x64\x65\x73\x63\x00\x00\x00\x00\x00\x00\x00\x05\x75\x52\x47\x42\x00\x00\x00\x00\x00\x00\x00\x00\
        \x00\x00\x00\x00\x74\x65\x78\x74\x00\x00\x00\x00\x43\x43\x30\x00\x58\x59\x5a\x20\x00\x00\x00\x00\
        \x00\x00\xf3\x54\x00\x01\x00\x00\x00\x01\x16\xc9\x58\x59\x5a\x20\x00\x00\x00\x00\x00\x00\x6f\xa0\
        \x00\x00\x38\xf2\x00\x00\x03\x8f\x58\x59\x5a\x20\x00\x00\x00\x00\x00\x00\x62\x96\x00\x00\xb7\x89\
        \x00\x00\x18\xda\x58\x59\x5a\x20\x00\x00\x00\x00\x00\x00\x24\xa0\x00\x00\x0f\x85\x00\x00\xb6\xc4\
        \x63\x75\x72\x76\x00\x00\x00\x00\x00\x00\x00\x2a\x00\x00\x00\x7c\x00\xf8\x01\x9c\x02\x75\x03\x83\
        \x04\xc9\x06\x4e\x08\x12\x0a\x18\x0c\x62\x0e\xf4\x11\xcf\x14\xf6\x18\x6a\x1c\x2e\x20\x43\x24\xac\
        \x29\x6a\x2e\x7e\x33\xeb\x39\xb3\x3f\xd6\x46\x57\x4d\x36\x54\x76\x5c\x17\x64\x1d\x6c\x86\x75\x56\
        \x7e\x8d\x88\x2c\x92\x36\x9c\xab\xa7\x8c\xb2\xdb\xbe\x99\xca\xc7\xd7\x65\xe4\x77\xf1\xf9\xff\xff";

/// `text` as a PDF/A file carries it, the same in the information
/// dictionary and in the XMP packet: without the characters XML 1.0 has no
/// way to write, and no longer than a PDF/A string may be.
fn archival_text(text: &str) -> String {
    let mut units = 0;
    text.chars()
        .filter(|c| matches!(c, '\t' | '\n' | '\r' | ' '..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{1_0000}'..))
        .take_while(|c| {
            units += c.len_utf16();
            units <= PDFA_MAX_TEXT_UNITS
        })
        .collect()
}

/// `info` with each text through [`archival_text`].
fn archival_info(info: &PdfInfo) -> PdfInfo {
    let clean = |text: &Option<String>| text.as_deref().map(archival_text);
    PdfInfo {
        title: clean(&info.title),
        author: clean(&info.author),
        subject: clean(&info.subject),
        keywords: clean(&info.keywords),
        created: info.created,
    }
}

/// `text` as XML character data. A carriage return is written as a
/// reference, because an XML reader turns a bare one into a line feed.
fn xml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#xD;"),
            other => out.push(other),
        }
    }
    out
}

/// The XMP packet of a PDF/A-2b file: what the file is, and everything the
/// information dictionary says, each in the property PDF/A pairs it with
/// (ISO 19005-1, 6.7.3: the title, author and subject in Dublin Core, the
/// keywords and producer in the PDF schema, the date in the XMP one).
///
/// `info` has been through [`archival_text`]. The packet's header carries
/// no `bytes` or `encoding` attribute, which PDF/A forbids, and the packet is
/// marked read-only: there is no padding to edit it in place.
fn xmp_packet(info: &PdfInfo) -> String {
    let mut out = String::from(concat!(
        "<?xpacket begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n",
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n",
        "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n",
        "<rdf:Description rdf:about=\"\"",
        " xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\"",
        " xmlns:dc=\"http://purl.org/dc/elements/1.1/\"",
        " xmlns:pdf=\"http://ns.adobe.com/pdf/1.3/\"",
        " xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\">\n",
        "<pdfaid:part>2</pdfaid:part>\n",
        "<pdfaid:conformance>B</pdfaid:conformance>\n",
    ));
    // Writing to a String cannot fail.
    if let Some(title) = &info.title {
        let _ = writeln!(out, "<dc:title><rdf:Alt><rdf:li xml:lang=\"x-default\">{}</rdf:li></rdf:Alt></dc:title>", xml_text(title));
    }
    if let Some(author) = &info.author {
        let _ = writeln!(out, "<dc:creator><rdf:Seq><rdf:li>{}</rdf:li></rdf:Seq></dc:creator>", xml_text(author));
    }
    if let Some(subject) = &info.subject {
        let _ = writeln!(
            out,
            "<dc:description><rdf:Alt><rdf:li xml:lang=\"x-default\">{}</rdf:li></rdf:Alt></dc:description>",
            xml_text(subject)
        );
    }
    if let Some(keywords) = &info.keywords {
        let _ = writeln!(out, "<pdf:Keywords>{}</pdf:Keywords>", xml_text(keywords));
    }
    let _ = writeln!(out, "<pdf:Producer>{}</pdf:Producer>", xml_text(PRODUCER));
    if let Some(created) = info.created {
        let _ = writeln!(out, "<xmp:CreateDate>{}</xmp:CreateDate>", created.xmp());
    }
    out.push_str("</rdf:Description>\n</rdf:RDF>\n</x:xmpmeta>\n<?xpacket end=\"r\"?>");
    out
}

/// A file identifier: 128 bits worked out from every byte of `file` (FNV-1a),
/// as 32 hexadecimal digits.
///
/// An identifier has only to differ between files, and this one reads no
/// clock and draws no random number, so the same pages and options give the
/// same file every time.
fn file_identifier(file: &[u8]) -> String {
    const OFFSET: u128 = 0x6C62_272E_07BB_0142_62B8_2175_6295_C58D;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013B;
    let hash = file.iter().fold(OFFSET, |hash, byte| (hash ^ u128::from(*byte)).wrapping_mul(PRIME));
    format!("{hash:032X}")
}

/// The document information dictionary: what [`PdfInfo`] holds, and this
/// crate as the producer.
fn info_dictionary(info: &PdfInfo) -> String {
    let mut out = String::from("<<");
    let entries = [
        ("Title", &info.title),
        ("Author", &info.author),
        ("Subject", &info.subject),
        ("Keywords", &info.keywords),
    ];
    for (key, value) in entries {
        if let Some(value) = value {
            let _ = write!(out, " /{key} {}", pdf_string(value));
        }
    }
    if let Some(created) = info.created {
        let _ = write!(out, " /CreationDate ({})", created.formatted());
    }
    let _ = write!(out, " /Producer ({PRODUCER}) >>");
    out
}

/// A page's content stream: the line that draws its image, as it is, and for
/// a page with words that line and the words after it, deflated.
fn page_content(image: String, text: Option<&str>) -> (String, Vec<u8>) {
    match text {
        Some(text) => stream_object("", format!("{image}\n{text}\n").as_bytes()),
        None => (format!("<< /Length {} >>", image.len()), image.into_bytes()),
    }
}

/// The font's six objects, the first of which is numbered `font_id`, as
/// Tesseract's PDF output builds them: a composite font whose two-byte codes
/// are used as they are (Identity-H), the TrueType font with one glyph that
/// descends from it, the map from code to glyph, the map from code to
/// character, the font's description (fixed pitch and symbolic; its box is
/// the one glyph's) and the font file.
fn font_objects(font_id: usize, astral: &[char]) -> [(String, Option<Vec<u8>>); FONT_OBJECTS] {
    let (glyphs, glyph_data) = stream_object("", &cid_to_gid_map());
    let (characters, character_data) = stream_object("", to_unicode_map(astral).as_bytes());
    [
        (
            format!(
                "<< /Type /Font /Subtype /Type0 /BaseFont /GlyphLessFont /Encoding /Identity-H /DescendantFonts [ {} 0 R ] /ToUnicode {} 0 R >>",
                font_id + 1,
                font_id + 3
            ),
            None,
        ),
        (
            format!(
                "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /GlyphLessFont /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor {} 0 R /CIDToGIDMap {} 0 R /DW {GLYPH_ADVANCE} >>",
                font_id + 4,
                font_id + 2
            ),
            None,
        ),
        (glyphs, Some(glyph_data)),
        (characters, Some(character_data)),
        (
            format!(
                "<< /Type /FontDescriptor /FontName /GlyphLessFont /Flags 5 /FontBBox [ 0 0 {GLYPH_ADVANCE} 1000 ] /ItalicAngle 0 /Ascent 1000 /Descent -1 /CapHeight 1000 /StemV 80 /FontFile2 {} 0 R >>",
                font_id + 5
            ),
            None,
        ),
        (format!("<< /Length1 {0} /Length {0} >>", GLYPHLESS_FONT.len()), Some(GLYPHLESS_FONT.to_vec())),
    ]
}

/// Lay the images out as a PDF: a catalog, the page tree, for each page its
/// page object, its content and its image, and last the document
/// information. A file with text has the font's six objects after the last
/// page: the font as the pages name it, the font that descends from it, the
/// map from code to glyph, the map from code to character, the font's
/// description and the font file. A PDF/A file has its XMP packet and its
/// colour profile before the information, and an identifier in its trailer.
///
/// A page without text has the one line of content it always had. A page
/// with text has the same line and its words after it, deflated.
fn write(images: &[Placed], astral: &[char], info: &PdfInfo, conformance: PdfConformance) -> Vec<u8> {
    let archival = conformance == PdfConformance::PdfA2b;
    let cleaned = archival.then(|| archival_info(info));
    let info = cleaned.as_ref().unwrap_or(info);
    let mut out: Vec<u8> = Vec::new();
    // PDF/A-2 is a profile of PDF 1.7 and takes any header up to that one; a
    // plain file uses nothing past 1.4. The second line's high bytes tell
    // transfer tools the file is binary, and PDF/A asks for them.
    out.extend_from_slice(if archival { b"%PDF-1.7\n" } else { b"%PDF-1.4\n" });
    out.extend_from_slice(b"%\xE2\xE3\xCF\xD3\n");
    // Objects 1 and 2 are the catalog and the page tree; page n (from 0) has
    // its page object at 3 + 3n, its content at 4 + 3n and its image at 5 + 3n.
    // Then the font's objects, when any page has text; then, in a PDF/A file,
    // the XMP packet and the colour profile; and last the document
    // information.
    let count = images.len();
    let font_id = 3 + count * 3;
    let has_text = images.iter().any(|placed| placed.text.is_some());
    let metadata_id = font_id + if has_text { FONT_OBJECTS } else { 0 };
    let profile_id = metadata_id + 1;
    let mut offsets: Vec<usize> = Vec::with_capacity(3 + count * 3);
    let mut object = |out: &mut Vec<u8>, head: &str, stream: Option<&[u8]>| {
        offsets.push(out.len());
        let number = offsets.len();
        // Writing to a String cannot fail.
        let mut text = String::new();
        let _ = write!(text, "{number} 0 obj\n{head}\n");
        out.extend_from_slice(text.as_bytes());
        if let Some(stream) = stream {
            out.extend_from_slice(b"stream\n");
            out.extend_from_slice(stream);
            out.extend_from_slice(b"\nendstream\n");
        }
        out.extend_from_slice(b"endobj\n");
    };

    let catalog = if archival {
        format!(
            "<< /Type /Catalog /Pages 2 0 R /Metadata {metadata_id} 0 R /OutputIntents [ << /Type /OutputIntent /S /GTS_PDFA1 /OutputConditionIdentifier (sRGB) /Info (sRGB) /DestOutputProfile {profile_id} 0 R >> ] >>"
        )
    } else {
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned()
    };
    object(&mut out, &catalog, None);
    let kids: String = (0..count).map(|page| format!("{} 0 R ", 3 + page * 3)).collect();
    object(
        &mut out,
        &format!("<< /Type /Pages /Count {count} /Kids [ {}] >>", kids),
        None,
    );
    for (page, Placed { image, source, dpi, text }) in images.iter().enumerate() {
        let (content_id, image_id) = (4 + page * 3, 5 + page * 3);
        let (width, height) = (points(source.0, *dpi), points(source.1, *dpi));
        let font = if text.is_some() { format!(" /Font << /F1 {font_id} 0 R >>") } else { String::new() };
        object(
            &mut out,
            &format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Resources << /XObject << /Im0 {image_id} 0 R >>{font} >> /Contents {content_id} 0 R >>"
            ),
            None,
        );
        // The image is one unit square; the matrix stretches it over the page.
        let content = format!("q {width} 0 0 {height} 0 0 cm /Im0 Do Q");
        let (head, data) = page_content(content, text.as_deref());
        object(&mut out, &head, Some(&data));
        object(
            &mut out,
            &format!(
                "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {} /BitsPerComponent {} {} /Length {} >>",
                image.width,
                image.height,
                image.colour_space,
                image.bits,
                image.filter,
                image.data.len()
            ),
            Some(&image.data),
        );
    }

    for (head, stream) in has_text.then(|| font_objects(font_id, astral)).into_iter().flatten() {
        object(&mut out, &head, stream.as_deref());
    }

    if archival {
        // Not compressed: a tool that knows nothing of PDF can find the
        // packet by its markers.
        let packet = xmp_packet(info);
        object(
            &mut out,
            &format!("<< /Type /Metadata /Subtype /XML /Length {} >>", packet.len()),
            Some(packet.as_bytes()),
        );
        object(&mut out, &format!("<< /N 3 /Length {} >>", SRGB_PROFILE.len()), Some(SRGB_PROFILE));
    }
    object(&mut out, &info_dictionary(info), None);
    let info_id = offsets.len();
    // The same twice: the second is for a later revision of the file to
    // change, and this is the first.
    let identifier = if archival {
        let id = file_identifier(&out);
        format!(" /ID [ <{id}> <{id}> ]")
    } else {
        String::new()
    };

    let table_at = out.len();
    let mut table = String::new();
    let _ = write!(table, "xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1);
    for offset in &offsets {
        let _ = write!(table, "{offset:010} 00000 n \n");
    }
    let _ = write!(
        table,
        "trailer\n<< /Size {} /Root 1 0 R /Info {info_id} 0 R{identifier} >>\nstartxref\n{table_at}\n%%EOF\n",
        offsets.len() + 1
    );
    out.extend_from_slice(table.as_bytes());
    out
}

#[cfg(test)]
mod tests {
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

    fn page(image: &DynamicImage, dpi: Option<u32>) -> ScannedPage {
        png_page(image_ops::encode_png(image).unwrap(), dpi)
    }

    fn png_page(bytes: Vec<u8>, dpi: Option<u32>) -> ScannedPage {
        ScannedPage {
            bytes,
            content_type: "image/png",
            delivered_dpi: dpi,
        }
    }

    fn gray(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageLuma8(GrayImage::from_fn(width, height, |x, y| Luma([((x + y) % 251) as u8])))
    }

    /// A page the way a scanner sees paper: a slow gradient under grain, which
    /// a PNG stores badly and a JPEG well.
    fn scanned(width: u32, height: u32, colour: bool) -> DynamicImage {
        let mut seed = 0x2545_F491_u32;
        let rgb = RgbImage::from_fn(width, height, |x, y| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let level = u8::try_from(60 + (x + y) % 150 + seed % 17).unwrap();
            Rgb([level, level - 30, level - 60])
        });
        if colour {
            DynamicImage::ImageRgb8(rgb)
        } else {
            DynamicImage::ImageLuma8(DynamicImage::ImageRgb8(rgb).to_luma8())
        }
    }

    fn lossless() -> PdfOptions {
        PdfOptions {
            compression: PdfCompression::Lossless,
            ..PdfOptions::default()
        }
    }

    fn text(pdf: &[u8]) -> String {
        String::from_utf8_lossy(pdf).into_owned()
    }

    /// Every offset in the cross-reference table points at the object it
    /// names, the trailer points at the table and names the last object as
    /// the document information: what a reader relies on.
    fn assert_well_formed(pdf: &[u8]) -> usize {
        let body = text(pdf);
        assert!((body.starts_with("%PDF-1.4\n") || body.starts_with("%PDF-1.7\n")) && body.ends_with("%%EOF\n"));
        let table_at: usize = body
            .rsplit("startxref\n")
            .next()
            .and_then(|tail| tail.lines().next())
            .and_then(|line| line.parse().ok())
            .expect("a startxref");
        assert!(pdf[table_at..].starts_with(b"xref\n"), "startxref points at the table");
        let table = String::from_utf8_lossy(&pdf[table_at..]).into_owned();
        let mut lines = table.lines().skip(1);
        let size: usize = lines
            .next()
            .and_then(|line| line.strip_prefix("0 "))
            .and_then(|count| count.parse().ok())
            .expect("a subsection header");
        assert_eq!(lines.next(), Some("0000000000 65535 f "));
        let mut last = 0;
        for number in 1..size {
            let line = lines.next().expect("an entry per object");
            assert_eq!(line.len(), 19, "nineteen characters and the line end make twenty");
            last = line[..10].parse().expect("an offset");
            let expected = format!("{number} 0 obj\n");
            assert!(pdf[last..].starts_with(expected.as_bytes()), "object {number} is at its offset");
        }
        assert!(table.contains(&format!("<< /Size {size} /Root 1 0 R /Info {} 0 R", size - 1)));
        assert!(text(&pdf[last..]).contains("/Producer (paperpath "), "the last object is the information");
        size - 1
    }

    #[test]
    fn pages_become_one_well_formed_file_sized_by_their_resolution() {
        // Letter at 100 dpi, and half of it at 200: both 8.5 in wide.
        let pages = [page(&gray(850, 1100), Some(100)), page(&gray(1700, 1100), Some(200))];
        let pdf = pages_to_pdf_with(&pages, &lossless()).unwrap();
        assert_eq!(assert_well_formed(&pdf), 2 + 2 * 3 + 1);
        let body = text(&pdf);
        assert!(body.contains("/Count 2 /Kids [ 3 0 R 6 0 R ]"));
        assert!(body.contains("/MediaBox [0 0 612.00 792.00]"), "letter");
        assert!(body.contains("/MediaBox [0 0 612.00 396.00]"), "half letter");
        assert!(body.contains("/Width 850 /Height 1100 /ColorSpace /DeviceGray /BitsPerComponent 8"));
        assert!(body.contains("/Predictor 15 /Colors 1 /BitsPerComponent 8 /Columns 850"));
    }

    #[test]
    fn a_plain_png_is_placed_without_being_recompressed() {
        let source = page(&gray(300, 200), None);
        let embedded = png_as_it_is(&source.bytes).expect("a plain PNG");
        // What was lifted is still the picture: put back in a PNG, it decodes
        // to the same pixels.
        let rebuilt = image_ops::decode(&png(8, 300, 200, &embedded.data)).expect("the lifted data is a PNG's");
        assert_eq!(rebuilt.to_luma8(), gray(300, 200).to_luma8());
        let pdf = pages_to_pdf_with(&[source], &lossless()).unwrap();
        assert!(
            pdf.windows(embedded.data.len()).any(|window| window == embedded.data),
            "the same bytes are in the file"
        );
    }

    /// A gray PNG of `bits` a sample round `zlib`.
    fn png(bits: u8, width: u32, height: u32, zlib: &[u8]) -> Vec<u8> {
        png_with(bits, width, height, None, zlib)
    }

    /// [`png`], with one gray level marked as transparent.
    fn png_with(bits: u8, width: u32, height: u32, transparent: Option<u16>, zlib: &[u8]) -> Vec<u8> {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut chunk = |kind: &[u8; 4], body: &[u8]| {
            png.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes());
            png.extend_from_slice(kind);
            png.extend_from_slice(body);
            png.extend_from_slice(&crc(kind, body).to_be_bytes());
        };
        let mut header = Vec::new();
        header.extend_from_slice(&width.to_be_bytes());
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[bits, 0, 0, 0, 0]);
        chunk(b"IHDR", &header);
        if let Some(level) = transparent {
            chunk(b"tRNS", &level.to_be_bytes());
        }
        chunk(b"IDAT", zlib);
        chunk(b"IEND", &[]);
        png
    }

    fn crc(kind: &[u8; 4], body: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for byte in kind.iter().chain(body) {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    /// A blank white one-bit PNG whose rows are stored without compression,
    /// as a scanner in a hurry writes them: larger than its JPEG would be.
    fn bilevel(width: u32, height: u32) -> Vec<u8> {
        let row = 1 + (width as usize).div_ceil(8);
        let mut raw = vec![0xFF_u8; row * height as usize];
        raw.iter_mut().step_by(row).for_each(|filter| *filter = 0);
        let (mut a, mut b) = (1_u32, 0_u32);
        let mut zlib = vec![0x78, 0x01];
        let mut blocks = raw.chunks(0xFFFF).peekable();
        while let Some(block) = blocks.next() {
            let length = u16::try_from(block.len()).unwrap();
            zlib.push(u8::from(blocks.peek().is_none()));
            zlib.extend_from_slice(&length.to_le_bytes());
            zlib.extend_from_slice(&(!length).to_le_bytes());
            zlib.extend_from_slice(block);
            for byte in block {
                a = (a + u32::from(*byte)) % 65_521;
                b = (b + a) % 65_521;
            }
        }
        zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
        png(1, width, height, &zlib)
    }

    #[test]
    fn a_scanned_page_is_stored_as_a_jpeg_by_default_and_the_file_is_smaller() {
        for (colour, space) in [(true, "/DeviceRGB"), (false, "/DeviceGray")] {
            let source = [page(&scanned(600, 800, colour), Some(100))];
            let exact = pages_to_pdf_with(&source, &lossless()).unwrap();
            let pdf = pages_to_pdf(&source).unwrap();
            assert_well_formed(&pdf);
            let body = text(&pdf);
            assert!(
                body.contains(&format!("/Width 600 /Height 800 /ColorSpace {space} /BitsPerComponent 8 /Filter /DCTDecode")),
                "colour {colour}: the channels are the page's"
            );
            assert!(text(&exact).contains("/Filter /FlateDecode"));
            assert!(pdf.len() * 2 < exact.len(), "{} against {} lossless", pdf.len(), exact.len());
            assert!(body.contains("/MediaBox [0 0 432.00 576.00]"));

            // A lower quality is a smaller file, down to the floor.
            let at = |quality| {
                let options = PdfOptions {
                    compression: PdfCompression::Jpeg { quality },
                    ..PdfOptions::default()
                };
                pages_to_pdf_with(&source, &options).unwrap().len()
            };
            assert!(at(40) < pdf.len());
            assert_eq!(at(0), at(MIN_JPEG_QUALITY));
        }
    }

    #[test]
    fn line_art_and_one_bit_pages_stay_lossless_under_jpeg() {
        // A white page with a ruled line: its PNG is far smaller than a JPEG.
        let mut ruled = GrayImage::from_pixel(600, 800, Luma([255]));
        (50..550).for_each(|x| ruled.put_pixel(x, 400, Luma([0])));
        let ruled = page(&DynamicImage::ImageLuma8(ruled), None);
        assert_eq!(pages_to_pdf(std::slice::from_ref(&ruled)).unwrap(), pages_to_pdf_with(&[ruled], &lossless()).unwrap());

        // One bit a pixel is kept even where a JPEG would be smaller.
        let blank = bilevel(800, 800);
        let stored = png_as_it_is(&blank).expect("a plain PNG").data;
        let as_jpeg = image_ops::encode_jpeg(&image_ops::decode(&blank).unwrap(), DEFAULT_JPEG_QUALITY).unwrap();
        assert!(as_jpeg.len() < stored.len(), "{} against {}", as_jpeg.len(), stored.len());
        let options = PdfOptions {
            max_dpi: Some(100),
            ..PdfOptions::default()
        };
        let pdf = pages_to_pdf_with(&[png_page(blank, Some(600))], &options).unwrap();
        assert!(text(&pdf).contains("/Width 800 /Height 800 /ColorSpace /DeviceGray /BitsPerComponent 1 /Filter /FlateDecode"));
        assert!(pdf.windows(stored.len()).any(|window| window == stored), "byte for byte");
    }

    #[test]
    fn a_jpeg_goes_in_as_it_is_whatever_is_asked() {
        let colour = DynamicImage::ImageRgb8(RgbImage::from_fn(240, 160, |x, y| Rgb([(x % 256) as u8, (y % 256) as u8, 90])));
        let jpeg = image_ops::encode_jpeg(&colour, 95).unwrap();
        let shrunk = PdfOptions {
            compression: PdfCompression::Jpeg { quality: 30 },
            max_dpi: Some(50),
            ..PdfOptions::default()
        };
        for options in [PdfOptions::default(), lossless(), shrunk] {
            let pdf = pages_to_pdf_with(
                &[ScannedPage {
                    bytes: jpeg.clone(),
                    content_type: "image/jpeg",
                    delivered_dpi: Some(200),
                }],
                &options,
            )
            .unwrap();
            assert_well_formed(&pdf);
            let body = text(&pdf);
            assert!(body.contains("/Width 240 /Height 160 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode"));
            assert!(body.contains(&format!("/Length {} >>", jpeg.len())));
            assert!(pdf.windows(jpeg.len()).any(|window| window == jpeg), "byte for byte");
            assert!(body.contains("/MediaBox [0 0 86.40 57.60]"));
        }
    }

    #[test]
    fn a_jpeg_a_reader_would_show_wrongly_is_decoded_and_not_placed() {
        let wide = DynamicImage::ImageRgb8(RgbImage::from_fn(240, 160, |x, _| Rgb([if x < 120 { 20 } else { 230 }, 90, 90])));
        let jpeg = image_ops::encode_jpeg(&wide, 95).unwrap();
        let as_page = |bytes: Vec<u8>| ScannedPage {
            bytes,
            content_type: "image/jpeg",
            delivered_dpi: Some(200),
        };

        // EXIF says "turn me a quarter clockwise": an APP1 segment after the
        // start-of-image marker, holding a one-entry TIFF directory.
        let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec();
        let mut held_sideways = jpeg[..2].to_vec();
        held_sideways.extend_from_slice(&[0xFF, 0xE1]);
        held_sideways.extend_from_slice(&u16::try_from(exif.len() + 2).unwrap().to_be_bytes());
        held_sideways.append(&mut exif);
        held_sideways.extend_from_slice(&jpeg[2..]);
        let pdf = pages_to_pdf(&[as_page(held_sideways.clone())]).unwrap();
        let body = text(&pdf);
        assert!(body.contains("/Width 160 /Height 240 /ColorSpace /DeviceRGB"), "upright");
        assert!(body.contains("/MediaBox [0 0 57.60 86.40]"));
        assert!(body.contains("/FlateDecode") && !body.contains("/DCTDecode"), "and not made a JPEG a second time");

        // A frame kind a PDF reader is not asked to decode (here the marker of
        // an arithmetic-coded one) is not placed either.
        let frame = jpeg.windows(2).position(|marker| marker == [0xFF, 0xC0]).unwrap();
        assert!(jpeg_as_it_is(&jpeg).is_some());
        for kind in [0xC3, 0xC5, 0xC9, 0xCA, 0xCF] {
            let mut other = jpeg.clone();
            other[frame + 1] = kind;
            assert!(jpeg_as_it_is(&other).is_none(), "{kind:#X}");
        }
        for kind in [0xC1, 0xC2] {
            let mut other = jpeg.clone();
            other[frame + 1] = kind;
            assert!(jpeg_as_it_is(&other).is_some(), "{kind:#X}");
        }
    }

    #[test]
    fn a_png_with_a_transparent_colour_is_flattened_and_not_placed() {
        // Black marked as transparent: on white paper it is white.
        let inked = GrayImage::from_fn(60, 40, |x, _| Luma([if x < 30 { 0 } else { 120 }]));
        let plain = image_ops::encode_png(&DynamicImage::ImageLuma8(inked)).unwrap();
        let zlib = png_as_it_is(&plain).expect("a plain PNG").data;
        let keyed = png_with(8, 60, 40, Some(0), &zlib);
        assert!(png_as_it_is(&keyed).is_none());
        let (embedded, _) = embed(&keyed, DEFAULT_DPI, &lossless()).unwrap();
        let stored = image_ops::decode(&png(8, 60, 40, &embedded.data)).unwrap().to_luma8();
        assert_eq!((stored.get_pixel(5, 5).0, stored.get_pixel(50, 5).0), ([255], [120]));
    }

    #[test]
    fn a_page_finer_than_the_limit_is_stored_smaller_on_the_same_sheet() {
        let source = [page(&scanned(1200, 600, false), Some(600))];
        for compression in [PdfCompression::default(), PdfCompression::Lossless] {
            let mut options = PdfOptions {
                compression,
                max_dpi: Some(300),
                ..PdfOptions::default()
            };
            let body = text(&pages_to_pdf_with(&source, &options).unwrap());
            assert!(body.contains("/Width 600 /Height 300 /ColorSpace /DeviceGray"), "{compression:?}");
            assert!(body.contains("/MediaBox [0 0 144.00 72.00]"), "{compression:?}: still two inches by one");
            // At or under the limit nothing is resampled.
            options.max_dpi = Some(600);
            assert!(text(&pages_to_pdf_with(&source, &options).unwrap()).contains("/Width 1200 /Height 600"));
        }
    }

    #[test]
    fn the_file_says_only_what_it_is_told_and_says_it_in_valid_strings() {
        let bare = text(&pages_to_pdf(&[page(&gray(10, 10), None)]).unwrap());
        let version = env!("CARGO_PKG_VERSION");
        assert!(bare.contains(&format!("<< /Producer (paperpath {version}) >>")), "nothing else by default");

        let mut options = PdfOptions::default();
        options.info.title = Some(r"Form (rev. 2) \ draft".to_owned());
        options.info.author = Some("Zoë 🖷".to_owned());
        options.info.keywords = Some("line\nbreak".to_owned());
        options.info.created = PdfDate::utc(2028, 2, 29, 9, 5, 0).and_then(|date| date.at_offset(-330));
        let pdf = pages_to_pdf_with(&[page(&gray(10, 10), None)], &options).unwrap();
        assert_well_formed(&pdf);
        let body = text(&pdf);
        assert!(body.contains(r"/Title (Form \(rev. 2\) \\ draft)"), "parentheses and the backslash are escaped");
        // UTF-16, big end first, after the mark; the printer is two units.
        assert!(body.contains("/Author <FEFF005A006F00EB0020D83DDDB7>"));
        assert!(body.contains("/Keywords <FEFF006C0069006E0065000A0062007200650061006B>"));
        assert!(body.contains("/CreationDate (D:20280229090500-05'30')"));
        assert!(!body.contains("/Subject"));

        assert_eq!(PdfDate::utc(2026, 12, 23, 23, 59, 59).unwrap().formatted(), "D:20261223235959Z");
        for unreal in [
            PdfDate::utc(2027, 2, 29, 0, 0, 0),
            PdfDate::utc(2026, 13, 1, 0, 0, 0),
            PdfDate::utc(2026, 4, 31, 0, 0, 0),
            PdfDate::utc(2026, 1, 1, 24, 0, 0),
            PdfDate::utc(10_000, 1, 1, 0, 0, 0),
            PdfDate::utc(2026, 1, 1, 0, 0, 0).and_then(|date| date.at_offset(1440)),
        ] {
            assert_eq!(unreal, None);
        }
    }

    #[test]
    fn a_page_with_transparency_is_flattened_onto_white_first() {
        // Clear except for a red block: the clear pixels are stored as black.
        let mut clear = RgbaImage::new(120, 80);
        for x in 20..60 {
            for y in 20..40 {
                clear.put_pixel(x, y, Rgba([200, 20, 20, 255]));
            }
        }
        let source = page(&DynamicImage::ImageRgba8(clear), None);
        assert!(png_as_it_is(&source.bytes).is_none(), "alpha is not placed as it is");
        for options in [lossless(), PdfOptions::default()] {
            let (embedded, _) = embed(&source.bytes, DEFAULT_DPI, &options).unwrap();
            assert_eq!((embedded.colour_space, embedded.width), ("/DeviceRGB", 120));
        }

        // And a page with no colour in it is written gray, at the default
        // resolution when nothing says another.
        let pale = page(&DynamicImage::ImageRgba8(RgbaImage::from_pixel(300, 300, Rgba([240, 240, 240, 255]))), None);
        let pdf = pages_to_pdf(&[pale]).unwrap();
        let body = text(&pdf);
        assert!(body.contains("/ColorSpace /DeviceGray"));
        assert!(body.contains("/MediaBox [0 0 72.00 72.00]"), "300 px at 300 dpi is an inch");
    }

    fn archival() -> PdfOptions {
        PdfOptions {
            conformance: PdfConformance::PdfA2b,
            ..PdfOptions::default()
        }
    }

    /// The stream of the object whose dictionary holds `marker`.
    fn stream_of<'a>(pdf: &'a [u8], marker: &str) -> &'a [u8] {
        let at = pdf.windows(marker.len()).position(|window| window == marker.as_bytes()).expect("the object");
        let length_at = at + text(&pdf[at..]).find("/Length ").expect("a length") + "/Length ".len();
        let length: usize = text(&pdf[length_at..length_at + 12]).split(' ').next().and_then(|digits| digits.parse().ok()).expect("digits");
        let start = length_at + pdf[length_at..].windows(7).position(|window| window == b"stream\n").expect("a stream") + 7;
        assert!(pdf[start + length..].starts_with(b"\nendstream\n"), "the length is the stream's");
        &pdf[start..start + length]
    }

    #[test]
    fn a_pdfa_file_says_what_it_is_and_carries_a_profile_and_an_identifier() {
        // Colour and gray in one file: the one RGB profile covers both.
        let pages = [page(&scanned(300, 400, true), Some(100)), page(&scanned(300, 400, false), Some(100))];
        let pdf = pages_to_pdf_with(&pages, &archival()).unwrap();
        // Two pages, then the packet, the profile and the information.
        assert_eq!(assert_well_formed(&pdf), 2 + 2 * 3 + 3);
        let body = text(&pdf);
        assert!(body.starts_with("%PDF-1.7\n"));
        assert!(body.contains("/ColorSpace /DeviceRGB") && body.contains("/ColorSpace /DeviceGray"));
        assert!(body.contains(
            "<< /Type /Catalog /Pages 2 0 R /Metadata 9 0 R /OutputIntents [ << /Type /OutputIntent /S /GTS_PDFA1 /OutputConditionIdentifier (sRGB) /Info (sRGB) /DestOutputProfile 10 0 R >> ] >>"
        ));

        let packet = text(stream_of(&pdf, "9 0 obj\n<< /Type /Metadata /Subtype /XML "));
        assert!(packet.starts_with("<?xpacket begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>") && packet.ends_with("<?xpacket end=\"r\"?>"));
        assert!(packet.contains("<pdfaid:part>2</pdfaid:part>\n<pdfaid:conformance>B</pdfaid:conformance>"));
        assert!(packet.contains(&format!("<pdf:Producer>{PRODUCER}</pdf:Producer>")) && !packet.contains("dc:title"));

        // The profile is whole, and is what its own header says it is.
        let profile = stream_of(&pdf, "10 0 obj\n<< /N 3 ");
        assert_eq!(profile, SRGB_PROFILE);
        assert_eq!(profile[..4], 456_u32.to_be_bytes());
        assert_eq!((&profile[12..20], &profile[36..40]), (&b"mntrRGB "[..], &b"acsp"[..]));

        // The identifier is of the content: the same file for the same
        // pages, another for another title.
        let identifier = |pdf: &[u8]| {
            let body = text(pdf);
            let (first, second) = body.rsplit("/ID [ <").next().and_then(|tail| tail.split_once("> ] >>")).and_then(|(ids, _)| ids.split_once("> <")).map(|(a, b)| (a.to_owned(), b.to_owned())).expect("an identifier");
            assert!(first.len() == 32 && first.chars().all(|c| c.is_ascii_hexdigit()) && first == second, "{first} {second}");
            first
        };
        assert_eq!(pdf, pages_to_pdf_with(&pages, &archival()).unwrap(), "byte for byte, every time");
        let mut titled = archival();
        titled.info.title = Some("Referral".to_owned());
        assert_ne!(identifier(&pdf), identifier(&pages_to_pdf_with(&pages, &titled).unwrap()));

        // A sheet PDF/A has no room for is refused and not written wrongly.
        let speck = [page(&gray(300, 300), Some(100)), page(&gray(10, 300), Some(300))];
        assert_eq!(pages_to_pdf_with(&speck, &archival()), Err(PdfError::PageSize { number: 2 }));
        assert!(pages_to_pdf(&speck).is_ok());
    }

    #[test]
    fn the_xmp_packet_and_the_information_say_the_same() {
        let mut options = archival();
        // What XML must escape, what it cannot carry at all (the bell), and
        // letters outside ASCII and outside the first plane.
        options.info.title = Some("Form <rev. 2> & \"draft\"\u{7} ]]>".to_owned());
        options.info.author = Some("Zoë 🖷".to_owned());
        options.info.subject = Some("line\nbreak\rreturn".to_owned());
        options.info.keywords = Some("é".repeat(20_000));
        options.info.created = PdfDate::utc(2028, 2, 29, 9, 5, 0).and_then(|date| date.at_offset(-330));
        let pdf = pages_to_pdf_with(&[page(&gray(100, 100), Some(100))], &options).unwrap();
        assert_well_formed(&pdf);
        let body = text(&pdf);
        let packet = String::from_utf8(stream_of(&pdf, "/Type /Metadata /Subtype /XML ").to_vec()).expect("UTF-8");

        // The bell is in neither.
        assert!(body.contains(r#"/Title (Form <rev. 2> & "draft" ]]>)"#));
        assert!(packet.contains(
            "<dc:title><rdf:Alt><rdf:li xml:lang=\"x-default\">Form &lt;rev. 2&gt; &amp; \"draft\" ]]&gt;</rdf:li></rdf:Alt></dc:title>"
        ));
        assert!(body.contains("/Author <FEFF005A006F00EB0020D83DDDB7>"));
        assert!(packet.contains("<dc:creator><rdf:Seq><rdf:li>Zoë 🖷</rdf:li></rdf:Seq></dc:creator>"));
        // A carriage return a reader would otherwise make a line feed.
        assert!(body.contains("/Subject <FEFF006C0069006E0065000A0062007200650061006B000D00720065007400750072006E>"));
        assert!(packet.contains("<rdf:li xml:lang=\"x-default\">line\nbreak&#xD;return</rdf:li></rdf:Alt></dc:description>"));
        // Cut where a PDF/A string must end, in both.
        assert!(body.contains(&format!("/Keywords <FEFF{}>", "00E9".repeat(PDFA_MAX_TEXT_UNITS))));
        assert!(packet.contains(&format!("<pdf:Keywords>{}</pdf:Keywords>", "é".repeat(PDFA_MAX_TEXT_UNITS))));
        assert!(body.contains("/CreationDate (D:20280229090500-05'30')"));
        assert!(packet.contains("<xmp:CreateDate>2028-02-29T09:05:00-05:30</xmp:CreateDate>"));
        assert_eq!(PdfDate::utc(2026, 12, 23, 9, 30, 0).unwrap().xmp(), "2026-12-23T09:30:00Z");

        // A plain file keeps the text as it was given.
        options.conformance = PdfConformance::Plain;
        let plain = text(&pages_to_pdf_with(&[page(&gray(100, 100), Some(100))], &options).unwrap());
        assert!(plain.contains("002200070020005D005D003E>") && !plain.contains("xpacket"));
    }

    #[test]
    fn a_plain_file_is_byte_for_byte_what_it_was_before_pdfa() {
        // Written by the commit before PDF/A output, from this same page: a
        // one-bit PNG built by hand, so no encoder's choices are in it. Only
        // the version in the producer, and with it where the table starts,
        // moves from release to release.
        const HEAD: &[u8] = b"\
            %PDF-1.4\n\
            %\xe2\xe3\xcf\xd3\n\
            1 0 obj\n\
            << /Type /Catalog /Pages 2 0 R >>\n\
            endobj\n\
            2 0 obj\n\
            << /Type /Pages /Count 1 /Kids [ 3 0 R ] >>\n\
            endobj\n\
            3 0 obj\n\
            << /Type /Page /Parent 2 0 R /MediaBox [0 0 288.00 72.00] /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>\n\
            endobj\n\
            4 0 obj\n\
            << /Length 35 >>\n\
            stream\n\
            q 288.00 0 0 72.00 0 0 cm /Im0 Do Q\n\
            endstream\n\
            endobj\n\
            5 0 obj\n\
            << /Type /XObject /Subtype /Image /Width 16 /Height 4 /ColorSpace /DeviceGray /BitsPerComponent 1 /Filter /FlateDecode /DecodeParms << /Predictor 15 /Colors 1 /BitsPerComponent 1 /Columns 16 >> /Length 23 >>\n\
            stream\n\
            x\x01\x01\x0c\x00\xf3\xff\x00\xff\xff\x00\xff\xff\x00\xff\xff\x00\xff\xff/\xdc\x07\xf9\n\
            endstream\n\
            endobj\n\
            6 0 obj\n\
            << /Title (Fixture \\(1\\)) /CreationDate (D:20261223093000Z) /Producer ";
        const TAIL: &[u8] = b"\
            >>\n\
            endobj\n\
            xref\n\
            0 7\n\
            0000000000 65535 f \n\
            0000000015 00000 n \n\
            0000000064 00000 n \n\
            0000000123 00000 n \n\
            0000000258 00000 n \n\
            0000000343 00000 n \n\
            0000000607 00000 n \n\
            trailer\n\
            << /Size 7 /Root 1 0 R /Info 6 0 R >>\n";
        let mut options = PdfOptions::default();
        options.info.title = Some("Fixture (1)".to_owned());
        options.info.created = PdfDate::utc(2026, 12, 23, 9, 30, 0);
        let pdf = pages_to_pdf_with(&[png_page(bilevel(16, 4), Some(4))], &options).unwrap();
        let table_at = 713 + PRODUCER.len() - "paperpath 0.2.0".len();
        let expected = [HEAD, format!("({PRODUCER}) ").as_bytes(), TAIL, format!("startxref\n{table_at}\n%%EOF\n").as_bytes()].concat();
        assert_eq!(pdf.escape_ascii().to_string(), expected.escape_ascii().to_string());
    }

    /// A stream this crate deflated, inflated: its data is a one-row gray
    /// PNG's, so a PNG is put back round it and decoded.
    fn inflated(pdf: &[u8], marker: &str) -> Vec<u8> {
        let at = pdf.windows(marker.len()).position(|window| window == marker.as_bytes()).expect("the object");
        let head = text(&pdf[at..]);
        let head = head.split("stream\n").next().unwrap();
        assert!(head.contains("/Filter /FlateDecode /DecodeParms << /Predictor 15 /Colors 1 /BitsPerComponent 8 /Columns "), "{head}");
        let columns: u32 = head.split("/Columns ").nth(1).and_then(|rest| rest.split(' ').next()).and_then(|digits| digits.parse().ok()).expect("columns");
        image_ops::decode(&png(8, columns, 1, stream_of(pdf, marker))).expect("a PNG's data").to_luma8().into_raw()
    }

    /// What a reader copies out of a page: each string in its content, its
    /// codes sent through the file's own code-to-character map.
    fn copied_out(pdf: &[u8], content_marker: &str, map_marker: &str) -> Vec<String> {
        let map = String::from_utf8(inflated(pdf, map_marker)).unwrap();
        let hex = |digits: &str| -> Vec<u16> { digits.as_bytes().chunks(4).map(|unit| u16::from_str_radix(std::str::from_utf8(unit).unwrap(), 16).unwrap()).collect() };
        let mut ranges = Vec::new();
        let mut singles = Vec::new();
        for line in map.lines().filter(|line| line.starts_with('<')) {
            let fields: Vec<Vec<u16>> = line.split(['<', '>', ' ']).filter(|field| !field.is_empty()).map(hex).collect();
            match fields.as_slice() {
                [first, last, to] => ranges.push((first[0], last[0], to[0])),
                [code, to] if map.contains("beginbfchar") => singles.push((code[0], to.clone())),
                _ => {}
            }
        }
        let content = String::from_utf8(inflated(pdf, content_marker)).unwrap();
        content
            .lines()
            .filter_map(|line| line.strip_suffix("> Tj"))
            .map(|line| {
                let mut units = Vec::new();
                for code in hex(line.rsplit('<').next().unwrap()) {
                    if let Some((_, to)) = singles.iter().find(|(from, _)| *from == code) {
                        units.extend_from_slice(to);
                    } else {
                        let (first, _, to) = ranges.iter().find(|(first, last, _)| (*first..=*last).contains(&code)).expect("every code is mapped");
                        units.push(to + (code - first));
                    }
                }
                String::from_utf16(&units).expect("whole characters")
            })
            .collect()
    }

    fn words(texts: &[&str]) -> PageText {
        let mut left = 10.0;
        PageText::new(
            texts
                .iter()
                .map(|word| {
                    left += 40.0;
                    Word::new((*word).to_owned(), left - 40.0, 20.0, 30.0, 10.0)
                })
                .collect(),
        )
    }

    #[test]
    fn words_are_written_as_invisible_text_in_an_embedded_font() {
        // 72 points square; one word 20 px by 10, its top left at (10, 20).
        let pages = [page(&gray(100, 100), Some(100)), page(&gray(100, 100), Some(100))];
        let texts = [Some(PageText::new(vec![Word::new("Hi".to_owned(), 10.0, 20.0, 20.0, 10.0)])), None];
        for (options, extra) in [(PdfOptions::default(), 0), (lossless(), 0), (archival(), 2)] {
            let pdf = pages_to_pdf_with_text(&pages, &texts, &options).unwrap();
            // Two pages, the font's six objects, the information.
            assert_eq!(assert_well_formed(&pdf), 2 + 2 * 3 + 6 + extra + 1);
            let body = text(&pdf);
            assert!(body.contains("/Resources << /XObject << /Im0 5 0 R >> /Font << /F1 9 0 R >> >> /Contents 4 0 R >>"));
            assert!(body.contains("/Resources << /XObject << /Im0 8 0 R >> >> /Contents 7 0 R >>"), "no font for a page without words");
            // The image's line as ever; then 7.2 points tall on a baseline
            // 30 px down, two characters stretched over 14.4 points.
            assert_eq!(
                String::from_utf8(inflated(&pdf, "\n4 0 obj\n")).unwrap(),
                "q 72.00 0 0 72.00 0 0 cm /Im0 Do Q\nBT\n3 Tr\n/F1 7.2 Tf 200 Tz 1 0 0 1 7.2 50.4 Tm <00480069> Tj\nET\n"
            );
            assert!(body.contains("7 0 obj\n<< /Length 34 >>\nstream\nq 72.00 0 0 72.00 0 0 cm /Im0 Do Q\nendstream"));

            assert!(body.contains("9 0 obj\n<< /Type /Font /Subtype /Type0 /BaseFont /GlyphLessFont /Encoding /Identity-H /DescendantFonts [ 10 0 R ] /ToUnicode 12 0 R >>"));
            assert!(body.contains("/Subtype /CIDFontType2 /BaseFont /GlyphLessFont") && body.contains("/FontDescriptor 13 0 R /CIDToGIDMap 11 0 R /DW 500 >>"));
            // Every code to glyph 1.
            let glyphs = inflated(&pdf, "\n11 0 obj\n");
            assert!(glyphs.len() == 131_072 && glyphs.chunks(2).all(|glyph| glyph == [0, 1]));
            // The font file is whole, and is the TrueType font its tables
            // say: ten of them, one glyph past the missing one, whose advance
            // is 1024 in an em of 2048, the /DW of 500.
            let font = stream_of(&pdf, "14 0 obj\n<< /Length1 572 ");
            assert_eq!(font, GLYPHLESS_FONT);
            assert_eq!((&font[..6], &font[0x108..0x10E]), (&[0, 1, 0, 0, 0, 10][..], &[0, 1, 0, 0, 0, 2][..]), "TrueType, ten tables; two glyphs");
            assert_eq!((&font[0xBE..0xC0], &font[0x18C..0x18E]), (&[0x08, 0x00][..], &[0x04, 0x00][..]), "units per em; glyph 1's advance");
            assert!(body.contains("/FontFile2 14 0 R >>"));
            if extra == 2 {
                assert!(body.contains("/Metadata 15 0 R") && body.contains("/DestOutputProfile 16 0 R"));
            }
            assert_eq!(pdf, pages_to_pdf_with_text(&pages, &texts, &options).unwrap(), "byte for byte, every time");
        }
    }

    #[test]
    fn what_is_written_is_what_a_reader_copies_out() {
        // Accents, what a PDF string would need escaped, three more scripts,
        // and two characters past the first 65,536, one of them twice.
        let given = ["Zoë", r"(rev.\2)", "<a&b>", "Ελληνικά", "кириллица", "日本語", "🖷", "a𝒜🖷"];
        let mut text = words(&given);
        // A line end and a bell inside a word are left out of it.
        text.words[0].text = "Z\no\u{7}ë".to_owned();
        let source = [page(&gray(400, 100), Some(100))];
        for options in [PdfOptions::default(), archival()] {
            let pdf = pages_to_pdf_with_text(&source, &[Some(text.clone())], &options).unwrap();
            assert_well_formed(&pdf);
            assert_eq!(copied_out(&pdf, "\n4 0 obj\n", "\n9 0 obj\n"), given.map(|word| if word == "a𝒜🖷" { word.to_owned() } else { format!("{word} ") }));
            let map = String::from_utf8(inflated(&pdf, "\n9 0 obj\n")).unwrap();
            assert!(map.contains("2 beginbfchar\n<D800> <D83DDDB7>\n<D801> <D835DC9C>\nendbfchar\n"), "one code a character, in the order met");
            assert!(map.contains("<D700> <D7FF> <D700>\n<E000> <E0FF> <E000>\n") && !map.contains("<D800> <D8FF>"));
            let content = String::from_utf8(inflated(&pdf, "\n4 0 obj\n")).unwrap();
            assert!(content.contains("<0028007200650076002E005C003200290020> Tj"), "nothing to escape in hexadecimal");
            assert!(content.ends_with("<0061D801D800> Tj\nET\n"));
        }
        // Nothing prints the words.
        let shown = format!("{text:?} {:?}", text.words[1]);
        assert!(shown.contains("<8 words>") && shown.contains("<8 bytes>") && !shown.contains("rev"), "{shown}");
    }

    #[test]
    fn a_page_without_words_is_the_file_it_always_was() {
        let pages = [page(&scanned(300, 400, true), Some(100)), page(&gray(100, 100), Some(100))];
        // Nothing that can be written: no text, text that is only control
        // characters, a rectangle with no size, one that is not a number,
        // and one too small to have a size in points.
        let mut unwritable = words(&["", "\n", "flat", "thin", "nowhere", "speck"]);
        unwritable.words[2].height = 0.0;
        unwritable.words[3].width = -4.0;
        unwritable.words[4].left = f32::NAN;
        unwritable.words[5].height = 0.001;
        for options in [PdfOptions::default(), lossless(), archival()] {
            let plain = pages_to_pdf_with(&pages, &options).unwrap();
            for texts in [vec![], vec![None, None, None], vec![Some(PageText::default())], vec![None, Some(unwritable.clone())]] {
                assert_eq!(pages_to_pdf_with_text(&pages, &texts, &options).unwrap(), plain);
            }
            // And the words on one page change nothing about the other.
            let one = pages_to_pdf_with_text(&pages, &[None, Some(words(&["word"]))], &options).unwrap();
            assert_eq!(stream_of(&one, "5 0 obj\n"), stream_of(&plain, "5 0 obj\n"));
            assert!(text(&one).contains("4 0 obj\n<< /Length 36 >>\nstream\nq 216.00 0 0 288.00 0 0 cm /Im0 Do Q\nendstream"));
        }
    }

    #[test]
    fn words_stay_where_they_were_on_a_page_stored_smaller_or_turned() {
        // Two inches by one at 600 dpi; the word's rectangle is in those
        // pixels however many are stored.
        let source = [page(&scanned(1200, 600, false), Some(600))];
        let word = Word::new("word".to_owned(), 300.0, 150.0, 400.0, 100.0);
        let content = |max_dpi, rotation| {
            let options = PdfOptions { max_dpi, ..PdfOptions::default() };
            let text = PageText { words: vec![word.clone()], rotation };
            let pdf = pages_to_pdf_with_text(&source, &[Some(text)], &options).unwrap();
            assert_eq!(text_of_width(&pdf), if max_dpi.is_some() { 600 } else { 1200 });
            String::from_utf8(inflated(&pdf, "\n4 0 obj\n")).unwrap()
        };
        let upright = content(None, 0.0);
        // 12 points tall, 48 wide over four characters; from 36 points in
        // and 30 up from the bottom of a 72 point page.
        assert!(upright.contains("/F1 12 Tf 200 Tz 1 0 0 1 36 42 Tm <0077006F00720064> Tj"), "{upright}");
        assert_eq!(content(Some(300), 0.0), upright);

        // Turned about its own centre, (60, 48) in points: reading down from
        // the top with its feet to the left, reading right to left from the
        // far corner, and reading up.
        assert!(content(None, 90.0).contains("200 Tz 0 -1 1 0 54 72 Tm"), "{}", content(None, 90.0));
        assert!(content(None, 180.0).contains("200 Tz -1 0 0 -1 84 54 Tm"), "{}", content(None, 180.0));
        assert!(content(None, 270.0).contains("200 Tz 0 1 -1 0 66 24 Tm"), "{}", content(None, 270.0));
        // A degree and a half of skew moves the start a little and tilts
        // the line.
        assert!(content(None, 1.5).contains("200 Tz 0.99966 -0.02618 0.02618 0.99966 35.85 42.63 Tm"), "{}", content(None, 1.5));
    }

    /// The width the first image in `pdf` is stored with.
    fn text_of_width(pdf: &[u8]) -> u32 {
        text(pdf).split("/Subtype /Image /Width ").nth(1).and_then(|rest| rest.split(' ').next()).and_then(|digits| digits.parse().ok()).expect("an image")
    }

    #[test]
    fn a_page_that_cannot_be_read_is_still_written_and_the_answer_says_which() {
        use std::cell::Cell;

        // A recogniser that reads the first page, finds nothing on the
        // second, fails on the third and would read the fourth.
        let pages = [gray(100, 100), gray(110, 100), gray(120, 100), gray(130, 100)].map(|image| page(&image, Some(100)));
        let asked = Cell::new(0);
        let recognize = |image: &DynamicImage| {
            asked.set(asked.get() + 1);
            match image.width() {
                110 => Ok(PageText::default()),
                120 => Err(OcrError::TimedOut { seconds: 120 }),
                _ => Ok(words(&["word", "another"])),
            }
        };
        let made = searchable_pdf_by(&pages, &archival(), &recognize).unwrap();
        assert_eq!(
            made.pages,
            [
                PageSearch::Searchable { words: 2 },
                PageSearch::NoWords,
                PageSearch::NotRead(OcrError::TimedOut { seconds: 120 }),
                PageSearch::Searchable { words: 2 }
            ]
        );
        assert_eq!((made.searchable_pages(), asked.get()), (2, 4));
        assert!(format!("{made:?}").starts_with(&format!("SearchablePdf {{ pdf: <{} bytes>, pages: [Searchable {{ words: 2 }}, NoWords, ", made.pdf.len())));
        assert_eq!(assert_well_formed(&made.pdf), 2 + 4 * 3 + 6 + 2 + 1);
        let texts = [Some(words(&["word", "another"])), None, None, Some(words(&["word", "another"]))];
        assert_eq!(made.pdf, pages_to_pdf_with_text(&pages, &texts, &archival()).unwrap());

        // Nothing to read with: found out once, every page written as it
        // would have been without, and the file not failed for it.
        asked.set(0);
        let missing = |_: &DynamicImage| {
            asked.set(asked.get() + 1);
            Err(OcrError::EngineMissing { detail: "there is no `tesseract` program".to_owned() })
        };
        let made = searchable_pdf_by(&pages, &PdfOptions::default(), &missing).unwrap();
        assert_eq!((made.searchable_pages(), asked.get()), (0, 1));
        assert!(made.pages.iter().all(|page| matches!(page, PageSearch::NotRead(OcrError::EngineMissing { .. }))));
        assert_eq!(made.pdf, pages_to_pdf(&pages).unwrap());

        // What fails the file is what fails it without recognition.
        assert_eq!(searchable_pdf_by(&[], &PdfOptions::default(), &missing), Err(PdfError::NoPages));
        let junk = [png_page(b"not an image".to_vec(), None)];
        assert!(matches!(searchable_pdf_by(&junk, &PdfOptions::default(), &missing), Err(PdfError::Page { number: 1, .. })));
    }

    #[test]
    fn no_pages_and_a_page_that_is_not_an_image_are_errors() {
        assert_eq!(pages_to_pdf(&[]), Err(PdfError::NoPages));
        let junk = png_page(b"not an image".to_vec(), None);
        let error = pages_to_pdf(&[page(&gray(10, 10), None), junk]).unwrap_err();
        assert!(matches!(error, PdfError::Page { number: 2, .. }), "{error:?}");
    }
}
