//! Put image files into one PDF, a page each.
//!
//! ```text
//! cargo run --example to_pdf -- out.pdf page-1.png page-2.png
//! ```

use paperpath::backend::ScannedPage;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let out = args.next().ok_or("usage: to_pdf <out.pdf> <image>...")?;
    let pages = args
        .map(|path| {
            std::fs::read(&path).map(|bytes| ScannedPage {
                bytes,
                content_type: "application/octet-stream",
                delivered_dpi: None,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let pdf = paperpath::pdf::pages_to_pdf(&pages)?;
    std::fs::write(&out, &pdf)?;
    println!("{out}: {} page(s), {} bytes", pages.len(), pdf.len());
    Ok(())
}
