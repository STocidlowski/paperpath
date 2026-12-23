//! `Windows.Media.Ocr`, the recogniser that comes with Windows.

use std::thread;

use image::GrayImage;
use windows::{
    Globalization::Language,
    Graphics::Imaging::{
        BitmapPixelFormat,
        SoftwareBitmap,
    },
    Media::Ocr::OcrEngine,
    Storage::Streams::DataWriter,
};
use windows_core::HSTRING;

use super::{
    OcrError,
    Reading,
    Word,
    fit,
};

/// `REGDB_E_CLASSNOTREG`: the class is not on this Windows.
const CLASS_NOT_REGISTERED: i32 = 0x8004_0154_u32.cast_signed();

/// Run `work` on a thread of its own and wait for it.
///
/// The recogniser is free-threaded, and a thread that has set up no COM
/// apartment is put in the multithreaded one the first time it asks for a
/// Windows Runtime class. The caller's thread may have set up anything (a
/// window's thread is single-threaded, and blocking it on an asynchronous
/// operation is the classic way to hang one), so the caller's thread is not
/// used. A panic in `work` is an error and not the caller's panic.
fn on_own_thread<T: Send>(work: impl FnOnce() -> Result<T, OcrError> + Send) -> Result<T, OcrError> {
    thread::scope(|scope| {
        thread::Builder::new()
            .name("paperpath-ocr".to_owned())
            .spawn_scoped(scope, work)
            .map_err(|error| OcrError::Failed {
                detail: format!("a thread for the recogniser could not be started: {error}"),
            })?
            .join()
            .unwrap_or_else(|_| {
                Err(OcrError::Failed {
                    detail: "the recogniser's thread ended without an answer".to_owned(),
                })
            })
    })
}

/// A Windows error while reaching the recogniser itself: the class missing
/// is the engine missing, anything else is a failure with its code.
fn unreachable_engine(error: &windows_core::Error) -> OcrError {
    if error.code().0 == CLASS_NOT_REGISTERED {
        OcrError::EngineMissing {
            detail: "this Windows has no Windows.Media.Ocr (class not registered)".to_owned(),
        }
    } else {
        failed("Windows.Media.Ocr could not be started", error)
    }
}

/// A failure with Windows' code and message, which name the system's state
/// and never the page.
fn failed(what: &str, error: &windows_core::Error) -> OcrError {
    OcrError::Failed {
        detail: format!("{what}: {:#010X} {}", error.code().0, error.message()),
    }
}

/// The languages there is a recogniser for, as BCP-47 tags.
pub(super) fn languages() -> Result<Vec<String>, OcrError> {
    on_own_thread(|| {
        let installed = OcrEngine::AvailableRecognizerLanguages().map_err(|error| unreachable_engine(&error))?;
        Ok(installed.into_iter().filter_map(|language| language.LanguageTag().ok()).map(|tag| tag.to_string_lossy()).collect())
    })
}

/// An engine for `language`, or for the user's languages, or failing those
/// for any language there is a recogniser for.
///
/// The functions that make an engine answer an error, and not an empty
/// engine, when there is no recogniser for the language.
fn engine_for(language: Option<&str>) -> Result<OcrEngine, OcrError> {
    if let Some(tag) = language {
        let none = || OcrError::NoLanguage { wanted: Some(tag.to_owned()) };
        let language = Language::CreateLanguage(&HSTRING::from(tag)).map_err(|_| none())?;
        // Asked first, so that a Windows without the class says so here.
        let supported = OcrEngine::IsLanguageSupported(&language).map_err(|error| unreachable_engine(&error))?;
        return if supported { OcrEngine::TryCreateFromLanguage(&language).map_err(|_| none()) } else { Err(none()) };
    }
    if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(engine);
    }
    let installed = OcrEngine::AvailableRecognizerLanguages().map_err(|error| unreachable_engine(&error))?;
    installed
        .into_iter()
        .find_map(|language| OcrEngine::TryCreateFromLanguage(&language).ok())
        .ok_or(OcrError::NoLanguage { wanted: None })
}

/// Read `image` as it lies.
///
/// An image with a side over the engine's limit (10,000 pixels where it was
/// asked) is refused by the engine, so it is given a smaller copy and the
/// rectangles are scaled back.
///
/// The engine straightens a page that is a few degrees off before it reads
/// it, and gives each word's rectangle on the straightened page, with the
/// angle it turned the text back by. Each rectangle's centre is turned by
/// that angle about the image's centre, which puts it on the page as given;
/// the rectangle keeps its size and the angle becomes the reading's skew.
pub(super) fn read(image: &GrayImage, language: Option<&str>) -> Result<Reading, OcrError> {
    on_own_thread(|| {
        let limit = OcrEngine::MaxImageDimension().map_err(|error| unreachable_engine(&error))?;
        let engine = engine_for(language)?;
        let (given, back) = fit(image, limit);
        let size = |pixels: u32| {
            i32::try_from(pixels).map_err(|_| OcrError::ImageTooLarge {
                width: image.width(),
                height: image.height(),
            })
        };
        let (width, height) = (size(given.width())?, size(given.height())?);
        let recognised = (|| {
            let writer = DataWriter::new()?;
            writer.WriteBytes(given.as_raw())?;
            let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&writer.DetachBuffer()?, BitmapPixelFormat::Gray8, width, height)?;
            engine.RecognizeAsync(&bitmap)?.join()
        })()
        .map_err(|error| failed("the page could not be read", &error))?;

        // No angle at all is a null reference, which reads as an error.
        #[allow(clippy::cast_possible_truncation)]
        let skew = recognised.TextAngle().and_then(|angle| angle.Value()).map_or(0.0, |angle| angle as f32);
        let (sin, cos) = skew.to_radians().sin_cos();
        // Pixel sizes are far inside what an f32 holds exactly.
        #[allow(clippy::cast_precision_loss)]
        let (centre_x, centre_y) = (given.width() as f32 / 2.0, given.height() as f32 / 2.0);
        let mut words = Vec::new();
        let lines = recognised.Lines().map_err(|error| failed("the reading had no lines", &error))?;
        for line in lines {
            let Ok(line_words) = line.Words() else {
                continue;
            };
            for word in line_words {
                let (Ok(text), Ok(at)) = (word.Text(), word.BoundingRect()) else {
                    continue;
                };
                // From the image's centre to the word's, on the straightened
                // page; turned clockwise by the skew, on the page as given.
                let (x, y) = (at.X + at.Width / 2.0 - centre_x, at.Y + at.Height / 2.0 - centre_y);
                let (x, y) = (centre_x + x * cos - y * sin, centre_y + x * sin + y * cos);
                words.push(Word::new(
                    text.to_string_lossy(),
                    (x - at.Width / 2.0) * back,
                    (y - at.Height / 2.0) * back,
                    at.Width * back,
                    at.Height * back,
                ));
            }
        }
        Ok(Reading { words, skew })
    })
}
