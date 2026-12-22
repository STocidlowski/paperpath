//! Resize a page: thumbnails, a bounded working copy, a 2x upscale.

use image::{
    DynamicImage,
    imageops::FilterType,
};

/// Double an image's dimensions with Lanczos3 resampling.
///
/// This is the step that makes a 300 dpi license capture decodable — see the
/// module docs. Saturating arithmetic keeps a pathological input from wrapping
/// into a tiny image.
#[must_use]
pub fn upscale_2x(image: &DynamicImage) -> DynamicImage {
    let width = image.width().saturating_mul(2);
    let height = image.height().saturating_mul(2);
    image.resize_exact(width, height, FilterType::Lanczos3)
}

/// Shrink an image so neither edge exceeds `max_edge`, preserving aspect.
///
/// Returns the image untouched when it already fits, so a small capture is not
/// needlessly resampled.
#[must_use]
pub fn downscale_to(image: &DynamicImage, max_edge: u32) -> DynamicImage {
    let edge = max_edge.max(1);
    if image.width() <= edge && image.height() <= edge {
        return image.clone();
    }
    image.thumbnail(edge, edge)
}

/// An RGBA thumbnail plus its dimensions, ready for an egui texture.
///
/// Downscaling before handing pixels to egui matters: a full-page 300 dpi
/// capture expands to roughly 47 MB as RGBA, and uploading that per page to
/// draw a postage stamp would stall the frame loop.
#[must_use]
pub fn thumbnail_rgba(image: &DynamicImage, max_edge: u32) -> (Vec<u8>, usize, usize) {
    let edge = max_edge.max(1);
    let thumb = image.thumbnail(edge, edge).to_rgba8();
    let width = usize::try_from(thumb.width()).unwrap_or(0);
    let height = usize::try_from(thumb.height()).unwrap_or(0);
    (thumb.into_raw(), width, height)
}

/// RGBA pixels of an image shrunk so neither edge exceeds `max_edge`; a smaller
/// image keeps its size (unlike [`thumbnail_rgba`], which upscales).
#[must_use]
pub fn downscale_rgba(image: &DynamicImage, max_edge: u32) -> (Vec<u8>, usize, usize) {
    let fitted = downscale_to(image, max_edge);
    let rgba = fitted.to_rgba8();
    let width = usize::try_from(rgba.width()).unwrap_or(0);
    let height = usize::try_from(rgba.height()).unwrap_or(0);
    (rgba.into_raw(), width, height)
}
