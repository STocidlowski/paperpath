//! Read the words on image files with whatever recogniser this build has
//! (`paperpath::ocr`) and say what came back, without the words.
//!
//! ```text
//! cargo run --release --features ocr --example ocr_probe -- page-1.png page-2.png
//! cargo run --release --features ocr --example ocr_probe -- --lang en-US --as-it-lies page-1.png
//! cargo run --release --features ocr --example ocr_probe -- --tsv page-1.png
//! ```
//!
//! It prints which engine there is and its languages, and for each image its
//! size, the number of words, how the text is turned and how long reading
//! took. `--lang` picks a language as the engine names it, and
//! `--as-it-lies` switches off the check of which way up the page is.
//!
//! `--tsv` also prints a row a word: left, top, width, height, confidence
//! and the word. The words are whatever is on the page: leave it off for a
//! page that is somebody's.

use std::time::Instant;

use paperpath::{
    image_ops,
    ocr::{
        self,
        OcrOptions,
    },
};

const USAGE: &str = "usage: ocr_probe [--lang NAME] [--as-it-lies] [--tsv] <image>...";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut options = OcrOptions::default();
    let mut tsv = false;
    let mut paths = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--lang" => options.language = Some(args.next().ok_or(USAGE)?),
            "--as-it-lies" => options.detect_orientation = false,
            "--tsv" => tsv = true,
            _ => paths.push(arg),
        }
    }
    let available = ocr::availability();
    match (&available.engine, &available.unavailable) {
        (Some(engine), _) => println!("engine: {engine:?}; languages: {}", available.languages.join(", ")),
        (None, Some(reason)) => println!("no engine: {reason}"),
        (None, None) => println!("no engine"),
    }
    if paths.is_empty() {
        return Err(USAGE.into());
    }
    for path in paths {
        let image = image_ops::decode_oriented(&std::fs::read(&path)?)?.image;
        let started = Instant::now();
        let text = ocr::recognize(&image, &options)?;
        println!(
            "{path}: {}x{}, {} word(s), text turned {:.2} degrees, read in {:.1?}",
            image.width(),
            image.height(),
            text.words.len(),
            text.rotation,
            started.elapsed()
        );
        if tsv {
            println!("left\ttop\twidth\theight\tconfidence\ttext");
            for word in &text.words {
                let confidence = word.confidence.map_or_else(String::new, |confidence| format!("{confidence:.0}"));
                println!("{:.1}\t{:.1}\t{:.1}\t{:.1}\t{confidence}\t{}", word.left, word.top, word.width, word.height, word.text);
            }
        }
    }
    Ok(())
}
