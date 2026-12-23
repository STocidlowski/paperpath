//! Put image files into one PDF, a page each.
//!
//! ```text
//! cargo run --example to_pdf -- out.pdf page-1.png page-2.png
//! cargo run --example to_pdf -- --quality 60 out.pdf page-1.png page-2.png
//! cargo run --example to_pdf -- --lossless out.pdf page-1.png page-2.png
//! cargo run --example to_pdf -- --pdfa --title "Referral" out.pdf page-1.png
//! cargo run --features ocr --example to_pdf -- --searchable out.pdf page-1.png
//! ```
//!
//! Pages are stored as JPEG at quality 80 unless `--quality N` or `--lossless`
//! says otherwise; `--max-dpi N` stores a finer page with fewer pixels. `--pdfa`
//! writes a PDF/A-2b file, and `--title TEXT` gives the file a title.
//! `--searchable` reads each page's words (`paperpath::ocr`, feature `ocr`) and
//! puts them in the file as invisible text; it prints how many words each page
//! gave, never the words.

use std::time::Instant;

use paperpath::{
    backend::ScannedPage,
    ocr::OcrOptions,
    pdf::{
        PageSearch,
        PdfCompression,
        PdfConformance,
        PdfOptions,
        pages_to_pdf_with,
        searchable_pdf,
    },
};

const USAGE: &str = "usage: to_pdf [--lossless | --quality N] [--max-dpi N] [--pdfa] [--searchable] [--title TEXT] <out.pdf> <image>...";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut options = PdfOptions::default();
    let mut searchable = false;
    let mut paths = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--lossless" => options.compression = PdfCompression::Lossless,
            "--quality" => {
                let quality = args.next().ok_or(USAGE)?.parse()?;
                options.compression = PdfCompression::Jpeg { quality };
            }
            "--max-dpi" => options.max_dpi = Some(args.next().ok_or(USAGE)?.parse()?),
            "--searchable" => searchable = true,
            "--pdfa" => options.conformance = PdfConformance::PdfA2b,
            "--title" => options.info.title = Some(args.next().ok_or(USAGE)?),
            _ => paths.push(arg),
        }
    }
    let mut paths = paths.into_iter();
    let out = paths.next().ok_or(USAGE)?;
    let pages = paths
        .map(|path| {
            std::fs::read(&path).map(|bytes| ScannedPage {
                bytes,
                content_type: "application/octet-stream",
                delivered_dpi: None,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let started = Instant::now();
    let pdf = if searchable {
        let made = searchable_pdf(&pages, &options, &OcrOptions::default())?;
        for (number, page) in made.pages.iter().enumerate() {
            match page {
                PageSearch::Searchable { words } => println!("page {}: {words} word(s)", number + 1),
                PageSearch::NoWords => println!("page {}: no words found", number + 1),
                PageSearch::NotRead(why) => println!("page {}: not read: {why}", number + 1),
                _ => println!("page {}: outcome not known to this example", number + 1),
            }
        }
        made.pdf
    } else {
        pages_to_pdf_with(&pages, &options)?
    };
    let took = started.elapsed();
    std::fs::write(&out, &pdf)?;
    println!("{out}: {} page(s), {} bytes, written in {took:.2?}", pages.len(), pdf.len());
    Ok(())
}
