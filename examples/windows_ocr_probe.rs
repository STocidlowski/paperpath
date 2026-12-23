//! Run Windows' built-in text recognition (`Windows.Media.Ocr`) over image
//! files and say what came back: a probe, to see what the engine does before
//! anything in the library depends on it.
//!
//! ```text
//! cargo run --release --features ocr-windows --example windows_ocr_probe -- page-1.png page-2.png
//! cargo run --release --features ocr-windows --example windows_ocr_probe -- --text page-1.png
//! cargo run --release --features ocr-windows --example windows_ocr_probe -- --tsv page-1.png
//! ```
//!
//! For each image it prints the size, the lines and words recognised, the
//! angle the engine read the text at, and how long decoding and recognising
//! took. `--text` prints the recognised text and `--tsv` a row a word (line,
//! word, left, top, width, height, text). The boxes are in pixels of the
//! image once it is turned upright by the angle printed, which is how the
//! engine gives them: on a skewed page they are not where the words are in
//! the image as it was given. `--lang TAG` picks a recogniser (`en-US`); without
//! it the user's own languages choose. `--turn 90|180|270` turns the image
//! clockwise first, to see what the engine makes of a page fed sideways.
//!
//! The first image pays for loading the recogniser: name an image twice to
//! see the difference. An image with a side past the engine's limit is made
//! smaller to fit and the boxes are scaled back.
//!
//! The recognised text is whatever is on the page. Leave `--text` and `--tsv`
//! off for a page that is somebody's.

#[cfg(not(windows))]
fn main() {
    eprintln!("windows_ocr_probe: Windows.Media.Ocr exists only on Windows");
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    probe::run()
}

#[cfg(windows)]
mod probe {
    use std::time::Instant;

    use image::{
        DynamicImage,
        imageops::FilterType,
    };
    use paperpath::image_ops;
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

    const USAGE: &str = "usage: windows_ocr_probe [--text] [--tsv] [--lang TAG] [--turn 90|180|270] <image>...";

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        let (mut text, mut tsv, mut language, mut turn) = (false, false, None, 0_u32);
        let mut paths = Vec::new();
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--text" => text = true,
                "--tsv" => tsv = true,
                "--lang" => language = Some(args.next().ok_or(USAGE)?),
                "--turn" => turn = args.next().ok_or(USAGE)?.parse()?,
                _ => paths.push(arg),
            }
        }
        if paths.is_empty() || !matches!(turn, 0 | 90 | 180 | 270) {
            return Err(USAGE.into());
        }

        let limit = OcrEngine::MaxImageDimension()?;
        let installed = OcrEngine::AvailableRecognizerLanguages()?
            .into_iter()
            .map(|language| language.LanguageTag().map(|tag| tag.to_string_lossy()))
            .collect::<Result<Vec<_>, _>>()?;
        println!("recognisers installed: {}; largest side {limit} px", installed.join(", "));

        let started = Instant::now();
        // Both answer an error, and not a null engine, when there is no
        // recogniser for the language.
        let engine = match &language {
            Some(tag) => OcrEngine::TryCreateFromLanguage(&Language::CreateLanguage(&HSTRING::from(tag))?),
            None => OcrEngine::TryCreateFromUserProfileLanguages(),
        }
        .map_err(|error| format!("no recogniser for the language asked for ({error})"))?;
        println!(
            "engine for {} made in {:.1?}",
            engine.RecognizerLanguage()?.LanguageTag()?.to_string_lossy(),
            started.elapsed()
        );

        for path in paths {
            let started = Instant::now();
            let decoded = image_ops::decode(&std::fs::read(&path)?)?;
            let decoded = match turn {
                90 => decoded.rotate90(),
                180 => decoded.rotate180(),
                270 => decoded.rotate270(),
                _ => decoded,
            };
            let (width, height) = (decoded.width(), decoded.height());
            // Over the limit the engine refuses the image, so it is given a
            // smaller one and its boxes are scaled back up.
            let longest = width.max(height);
            let (given, scale) = if longest > limit {
                let scale = f64::from(limit) / f64::from(longest);
                let side = |pixels: u32| u32::try_from(u64::from(pixels) * u64::from(limit) / u64::from(longest)).map_or(limit, |side| side.max(1));
                (decoded.resize_exact(side(width), side(height), FilterType::Triangle), 1.0 / scale)
            } else {
                (decoded, 1.0)
            };
            let bitmap = bitmap(&given)?;
            let decode = started.elapsed();

            let started = Instant::now();
            let result = engine.RecognizeAsync(&bitmap)?.join()?;
            let recognise = started.elapsed();

            // No angle at all is a null reference, which reads as an error.
            let angle = result.TextAngle().and_then(|angle| angle.Value()).ok();
            let lines = result.Lines()?;
            let line_count = lines.Size()?;
            let mut words = 0;
            let mut rows = Vec::new();
            for (line_number, line) in lines.into_iter().enumerate() {
                for (word_number, word) in line.Words()?.into_iter().enumerate() {
                    words += 1;
                    if tsv {
                        let at = word.BoundingRect()?;
                        let scaled = |value: f32| f64::from(value) * scale;
                        rows.push(format!(
                            "{line_number}\t{word_number}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{}",
                            scaled(at.X),
                            scaled(at.Y),
                            scaled(at.Width),
                            scaled(at.Height),
                            word.Text()?.to_string_lossy()
                        ));
                    }
                }
            }
            let angle = angle.map_or_else(|| "none".to_owned(), |angle| format!("{angle:.2}"));
            let shrunk = if scale > 1.0 {
                format!(" (given at {}x{})", given.width(), given.height())
            } else {
                String::new()
            };
            println!(
                "{path}: {width}x{height}{shrunk}, {line_count} line(s), {words} word(s), angle {angle}, decoded in {decode:.1?}, recognised in {recognise:.1?}"
            );
            if text {
                println!("{}", result.Text()?.to_string_lossy());
            }
            if tsv {
                println!("line\tword\tleft\ttop\twidth\theight\ttext");
                for row in &rows {
                    println!("{row}");
                }
            }
        }
        Ok(())
    }

    /// The image as the engine takes one: gray stays one byte a pixel, and
    /// anything else goes in as four.
    fn bitmap(image: &DynamicImage) -> Result<SoftwareBitmap, Box<dyn std::error::Error>> {
        let (width, height) = (i32::try_from(image.width())?, i32::try_from(image.height())?);
        let writer = DataWriter::new()?;
        let format = if image.color().has_color() || image.color().has_alpha() {
            let mut pixels = image_ops::flatten_on_white(image).into_rgba8().into_raw();
            // The engine's four-byte order is blue first.
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            writer.WriteBytes(&pixels)?;
            BitmapPixelFormat::Bgra8
        } else {
            writer.WriteBytes(image.to_luma8().as_raw())?;
            BitmapPixelFormat::Gray8
        };
        Ok(SoftwareBitmap::CreateCopyFromBuffer(&writer.DetachBuffer()?, format, width, height)?)
    }
}
