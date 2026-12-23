//! Scanned pages as one PDF: an image per page, each page the size the sheet
//! was.
//!
//! [`pages_to_pdf`] takes pages as a backend or [`crate::capture`] hands them
//! over and writes a PDF 1.4 file. There is no text layer: the file is what
//! the scanner saw, for sending or printing, and it is not searchable.
//!
//! Nothing is recompressed when it does not have to be. A JPEG goes in as it
//! is. A plain PNG (gray or RGB, not interlaced, no palette and no alpha) has
//! its compressed data lifted out and placed in the file unchanged, because a
//! PDF reader undoes the same filtering a PNG reader does. Anything else is
//! decoded, flattened onto white and written as such a PNG first.
//!
//! A page's size comes from its resolution: the one given, else the one in
//! its own header, else [`DEFAULT_DPI`].

use std::fmt::Write as _;

use thiserror::Error;

use crate::{
    backend::ScannedPage,
    dpi::header_dpi,
    image_ops,
};

/// The resolution assumed for a page that says none: a letter sheet scanned at
/// this comes out letter-sized.
pub const DEFAULT_DPI: u32 = 300;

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

/// Write `pages` as one PDF, in order.
///
/// # Errors
/// [`PdfError::NoPages`] for an empty slice, and [`PdfError::Page`] for a page
/// that is not an image this crate reads.
pub fn pages_to_pdf(pages: &[ScannedPage]) -> Result<Vec<u8>, PdfError> {
    if pages.is_empty() {
        return Err(PdfError::NoPages);
    }
    let mut images = Vec::with_capacity(pages.len());
    for (index, page) in pages.iter().enumerate() {
        let dpi = page
            .delivered_dpi
            .or_else(|| header_dpi(&page.bytes))
            .filter(|dpi| *dpi > 0)
            .unwrap_or(DEFAULT_DPI);
        let embedded = embed(&page.bytes).map_err(|detail| PdfError::Page {
            number: index + 1,
            detail,
        })?;
        images.push((embedded, dpi));
    }
    Ok(write(&images))
}

/// Turn one page's bytes into an image object's data.
fn embed(bytes: &[u8]) -> Result<Embedded, String> {
    if let Some(jpeg) = jpeg_as_it_is(bytes) {
        return Ok(jpeg);
    }
    if let Some(png) = png_as_it_is(bytes) {
        return Ok(png);
    }
    // Anything else: decode, put on white, and write the plain PNG that the
    // branch above lifts.
    let decoded = image_ops::decode(bytes).map_err(|error| error.to_string())?;
    let flat = image_ops::flatten_on_white(&decoded);
    let plain = if image_ops::has_colour(&flat) {
        image::DynamicImage::ImageRgb8(flat.to_rgb8())
    } else {
        image::DynamicImage::ImageLuma8(flat.to_luma8())
    };
    let png = image_ops::encode_png(&plain).map_err(|error| error.to_string())?;
    png_as_it_is(&png).ok_or_else(|| "the page could not be re-encoded".to_owned())
}

/// A baseline or progressive JPEG in gray or RGB, placed whole.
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
        // Start of frame, every kind but the three that are not frames
        // (0xC4 tables, 0xC8 reserved, 0xCC arithmetic conditioning).
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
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
/// alpha channel, 16-bit samples and interlacing answer [`None`].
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

/// A length in PDF points (1/72 in) for `pixels` at `dpi`, to two places.
fn points(pixels: u32, dpi: u32) -> String {
    let value = f64::from(pixels) * 72.0 / f64::from(dpi);
    format!("{value:.2}")
}

/// Lay the images out as a PDF: a catalog, the page tree, and for each page
/// its page object, its one-line content and its image.
fn write(images: &[(Embedded, u32)]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    // The second line's high bytes tell transfer tools the file is binary.
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
    // Objects 1 and 2 are the catalog and the page tree; page n (from 0) has
    // its page object at 3 + 3n, its content at 4 + 3n and its image at 5 + 3n.
    let count = images.len();
    let mut offsets: Vec<usize> = Vec::with_capacity(2 + count * 3);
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

    object(&mut out, "<< /Type /Catalog /Pages 2 0 R >>", None);
    let kids: String = (0..count).map(|page| format!("{} 0 R ", 3 + page * 3)).collect();
    object(
        &mut out,
        &format!("<< /Type /Pages /Count {count} /Kids [ {}] >>", kids),
        None,
    );
    for (page, (image, dpi)) in images.iter().enumerate() {
        let (content_id, image_id) = (4 + page * 3, 5 + page * 3);
        let (width, height) = (points(image.width, *dpi), points(image.height, *dpi));
        object(
            &mut out,
            &format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Resources << /XObject << /Im0 {image_id} 0 R >> >> /Contents {content_id} 0 R >>"
            ),
            None,
        );
        // The image is one unit square; the matrix stretches it over the page.
        let content = format!("q {width} 0 0 {height} 0 0 cm /Im0 Do Q");
        object(
            &mut out,
            &format!("<< /Length {} >>", content.len()),
            Some(content.as_bytes()),
        );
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

    let table_at = out.len();
    let mut table = String::new();
    let _ = write!(table, "xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1);
    for offset in &offsets {
        let _ = write!(table, "{offset:010} 00000 n \n");
    }
    let _ = write!(
        table,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{table_at}\n%%EOF\n",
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
        ScannedPage {
            bytes: image_ops::encode_png(image).unwrap(),
            content_type: "image/png",
            delivered_dpi: dpi,
        }
    }

    fn gray(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageLuma8(GrayImage::from_fn(width, height, |x, y| Luma([((x + y) % 251) as u8])))
    }

    fn text(pdf: &[u8]) -> String {
        String::from_utf8_lossy(pdf).into_owned()
    }

    /// Every offset in the cross-reference table points at the object it
    /// names, and the trailer points at the table: what a reader relies on.
    fn assert_well_formed(pdf: &[u8]) -> usize {
        let body = text(pdf);
        assert!(body.starts_with("%PDF-1.4\n") && body.ends_with("%%EOF\n"));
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
        for number in 1..size {
            let line = lines.next().expect("an entry per object");
            assert_eq!(line.len(), 19, "nineteen characters and the line end make twenty");
            let offset: usize = line[..10].parse().expect("an offset");
            let expected = format!("{number} 0 obj\n");
            assert!(pdf[offset..].starts_with(expected.as_bytes()), "object {number} is at its offset");
        }
        size - 1
    }

    #[test]
    fn pages_become_one_well_formed_file_sized_by_their_resolution() {
        // Letter at 100 dpi, and half of it at 200: both 8.5 in wide.
        let pdf = pages_to_pdf(&[page(&gray(850, 1100), Some(100)), page(&gray(1700, 1100), Some(200))]).unwrap();
        assert_eq!(assert_well_formed(&pdf), 2 + 2 * 3);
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
        assert_eq!(rebuilt(&embedded.data, 300, 200), gray(300, 200).to_luma8());
        let pdf = pages_to_pdf(&[source]).unwrap();
        assert!(
            pdf.windows(embedded.data.len()).any(|window| window == embedded.data),
            "the same bytes are in the file"
        );
    }

    /// A gray 8-bit PNG built round `zlib`, decoded.
    fn rebuilt(zlib: &[u8], width: u32, height: u32) -> GrayImage {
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
        header.extend_from_slice(&[8, 0, 0, 0, 0]);
        chunk(b"IHDR", &header);
        chunk(b"IDAT", zlib);
        chunk(b"IEND", &[]);
        image_ops::decode(&png).expect("the lifted data is a PNG's").to_luma8()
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

    #[test]
    fn a_jpeg_goes_in_as_it_is_and_colour_is_kept() {
        let colour = DynamicImage::ImageRgb8(RgbImage::from_fn(240, 160, |x, y| Rgb([(x % 256) as u8, (y % 256) as u8, 90])));
        let jpeg = image_ops::encode_jpeg(&colour, 80).unwrap();
        let pdf = pages_to_pdf(&[ScannedPage {
            bytes: jpeg.clone(),
            content_type: "image/jpeg",
            delivered_dpi: Some(200),
        }])
        .unwrap();
        assert_well_formed(&pdf);
        let body = text(&pdf);
        assert!(body.contains("/Width 240 /Height 160 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode"));
        assert!(body.contains(&format!("/Length {} >>", jpeg.len())));
        assert!(pdf.windows(jpeg.len()).any(|window| window == jpeg), "byte for byte");
        assert!(body.contains("/MediaBox [0 0 86.40 57.60]"));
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
        let embedded = embed(&source.bytes).unwrap();
        assert_eq!((embedded.colour_space, embedded.width), ("/DeviceRGB", 120));

        // And a page with no colour in it is written gray, at the default
        // resolution when nothing says another.
        let pale = page(&DynamicImage::ImageRgba8(RgbaImage::from_pixel(300, 300, Rgba([240, 240, 240, 255]))), None);
        let pdf = pages_to_pdf(&[pale]).unwrap();
        let body = text(&pdf);
        assert!(body.contains("/ColorSpace /DeviceGray"));
        assert!(body.contains("/MediaBox [0 0 72.00 72.00]"), "300 px at 300 dpi is an inch");
    }

    #[test]
    fn no_pages_and_a_page_that_is_not_an_image_are_errors() {
        assert_eq!(pages_to_pdf(&[]), Err(PdfError::NoPages));
        let junk = ScannedPage {
            bytes: b"not an image".to_vec(),
            content_type: "image/png",
            delivered_dpi: None,
        };
        let error = pages_to_pdf(&[page(&gray(10, 10), None), junk]).unwrap_err();
        assert!(matches!(error, PdfError::Page { number: 2, .. }), "{error:?}");
    }
}
