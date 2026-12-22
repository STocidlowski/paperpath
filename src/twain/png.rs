//! Raw TWAIN pixel rows to PNG.
//!
//! A memory transfer hands back uncompressed rows ([`TransferredImage`]). The
//! other backends return PNG, so this is where a TWAIN page becomes one. It is
//! pure and target-independent: no DSM, no Windows, tested on every host.
//!
//! ## What is understood
//!
//! Uncompressed (`TWCP_NONE`), chunky (not planar) pages of:
//!
//! * **1 bit per pixel** — most significant bit first, a set bit is white (`TWPF_CHOCOLATE`, the
//!   TWAIN default pixel flavor). Expanded to 8-bit gray.
//! * **8 bits per pixel**, one sample — gray.
//! * **24 bits per pixel**, three samples — RGB in that byte order.
//!
//! Anything else is [`TwainError::UnsupportedFormat`]. Rows labelled as a PNG
//! they are not would be worse than a failed scan.

use super::{
    TwUnit,
    TwainError,
    TwainPage,
    abi,
    dpi_from_per_unit,
    dpi_to_u32,
    fix32_to_f64,
    transfer::TransferredImage,
};

/// The MIME type of every page this module produces.
pub const CONTENT_TYPE: &str = "image/png";

/// Encode one assembled page as PNG.
///
/// `unit` is the `ICAP_UNITS` the acquisition ran in, which is the unit the
/// page's `TW_IMAGEINFO` resolution is counted in; it becomes
/// [`TwainPage::delivered_dpi`].
///
/// # Errors
/// [`TwainError::UnsupportedFormat`] for a compressed, planar or otherwise
/// unknown pixel layout, and [`TwainError::Transcode`] when the bytes do not
/// match the geometry or the encoder fails.
pub fn page_from_transfer(page: &TransferredImage, unit: TwUnit) -> Result<TwainPage, TwainError> {
    let image = page.image;
    if image.compression != abi::TWCP_NONE || image.planar {
        return Err(TwainError::UnsupportedFormat);
    }
    let short = || TwainError::Transcode {
        detail: format!(
            "{} bytes do not hold a {}x{} image at {} bits per pixel",
            page.bytes.len(),
            image.width,
            image.length,
            image.bits_per_pixel
        ),
    };
    let width = u32::try_from(image.width).map_err(|_| short())?;
    let height = u32::try_from(image.length).map_err(|_| short())?;
    let row = image.bytes_per_row();
    let needed = row.checked_mul(image.length).ok_or_else(short)?;
    let rows = page.bytes.get(..needed).ok_or_else(short)?;

    let decoded = match (image.bits_per_pixel, image.samples_per_pixel) {
        (1, 1) => {
            let mut gray = Vec::with_capacity(image.width.saturating_mul(image.length));
            for line in rows.chunks_exact(row.max(1)) {
                for x in 0..image.width {
                    let byte = line.get(x / 8).copied().unwrap_or(0);
                    let set = byte & (0x80 >> (x % 8)) != 0;
                    gray.push(if set { u8::MAX } else { 0 });
                }
            }
            image::GrayImage::from_raw(width, height, gray).map(image::DynamicImage::ImageLuma8)
        }
        (8, 1) => image::GrayImage::from_raw(width, height, rows.to_vec()).map(image::DynamicImage::ImageLuma8),
        (24, 3) => image::RgbImage::from_raw(width, height, rows.to_vec()).map(image::DynamicImage::ImageRgb8),
        _ => return Err(TwainError::UnsupportedFormat),
    }
    .ok_or_else(short)?;

    let mut bytes = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
        .map_err(|error| TwainError::Transcode {
            detail: error.to_string(),
        })?;

    Ok(TwainPage {
        bytes,
        content_type: CONTENT_TYPE.to_owned(),
        delivered_dpi: dpi_to_u32(dpi_from_per_unit(fix32_to_f64(page.info.x_resolution), unit)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::twain::{
        dsm::ImageInfo,
        f64_to_fix32,
        transfer::FullImage,
    };

    fn transferred(bytes: Vec<u8>, width: i32, length: i32, bits: i16, samples: i16) -> TransferredImage {
        let info = ImageInfo {
            x_resolution: f64_to_fix32(300.0),
            y_resolution: f64_to_fix32(300.0),
            image_width: width,
            image_length: length,
            samples_per_pixel: samples,
            bits_per_pixel: bits,
            planar: false,
            pixel_type: 0,
            compression: abi::TWCP_NONE,
        };
        TransferredImage {
            bytes,
            image: FullImage::from_info(&info).unwrap(),
            info,
            strips: 1,
        }
    }

    fn decode(page: &TwainPage) -> image::DynamicImage {
        assert_eq!(page.content_type, "image/png");
        image::load_from_memory_with_format(&page.bytes, image::ImageFormat::Png).unwrap()
    }

    #[test]
    fn rgb_rows_keep_their_channel_order_and_say_their_dpi() {
        let page = page_from_transfer(&transferred(vec![255, 0, 0, 0, 255, 0], 2, 1, 24, 3), TwUnit::Inches).unwrap();
        assert_eq!(page.delivered_dpi, Some(300));
        let rgb = decode(&page).to_rgb8();
        assert_eq!(rgb.get_pixel(0, 0).0, [255, 0, 0]);
        assert_eq!(rgb.get_pixel(1, 0).0, [0, 255, 0]);
    }

    #[test]
    fn gray_rows_pass_through() {
        let page = page_from_transfer(&transferred(vec![0, 128, 255, 7], 2, 2, 8, 1), TwUnit::Inches).unwrap();
        assert_eq!(decode(&page).to_luma8().into_raw(), [0, 128, 255, 7]);
    }

    #[test]
    fn one_bit_rows_are_msb_first_padded_per_row_and_a_set_bit_is_white() {
        // Ten pixels a row is two bytes a row; the six padding bits are not pixels.
        let rows = vec![0b1010_0000, 0b0100_0000, 0b0000_0000, 0b1111_1111];
        let page = page_from_transfer(&transferred(rows, 10, 2, 1, 1), TwUnit::Inches).unwrap();
        let gray = decode(&page).to_luma8();
        assert_eq!((gray.width(), gray.height()), (10, 2));
        let first: Vec<u8> = (0..10).map(|x| gray.get_pixel(x, 0).0[0]).collect();
        assert_eq!(first, [255, 0, 255, 0, 0, 0, 0, 0, 0, 255]);
        let second: Vec<u8> = (0..10).map(|x| gray.get_pixel(x, 1).0[0]).collect();
        assert_eq!(second, [0, 0, 0, 0, 0, 0, 0, 0, 255, 255]);
    }

    #[test]
    fn a_resolution_in_centimetres_is_converted_and_not_relabelled() {
        let mut image = transferred(vec![0], 1, 1, 8, 1);
        image.info.x_resolution = f64_to_fix32(118.11);
        let page = page_from_transfer(&image, TwUnit::Centimeters).unwrap();
        assert_eq!(page.delivered_dpi, Some(300));
    }

    #[test]
    fn a_layout_it_does_not_know_is_refused_rather_than_mislabelled() {
        let mut planar = transferred(vec![0; 6], 2, 1, 24, 3);
        planar.image.planar = true;
        assert_eq!(page_from_transfer(&planar, TwUnit::Inches), Err(TwainError::UnsupportedFormat));

        let mut compressed = transferred(vec![0; 6], 2, 1, 24, 3);
        compressed.image.compression = abi::TWCP_JPEG;
        assert_eq!(page_from_transfer(&compressed, TwUnit::Inches), Err(TwainError::UnsupportedFormat));

        let deep = transferred(vec![0; 4], 2, 1, 16, 1);
        assert_eq!(page_from_transfer(&deep, TwUnit::Inches), Err(TwainError::UnsupportedFormat));
    }

    #[test]
    fn a_short_page_is_an_error_and_not_a_shorter_image() {
        let short = transferred(vec![0; 5], 2, 1, 24, 3);
        assert!(matches!(
            page_from_transfer(&short, TwUnit::Inches),
            Err(TwainError::Transcode { .. })
        ));
    }
}
