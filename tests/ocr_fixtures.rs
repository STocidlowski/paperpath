//! The recogniser on this machine, on a drawn page.
//!
//! `tests/fixtures/orientation/mixed_arial.png` is a page of mixed-case
//! prose drawn by `scripts/make_orientation_fixtures.py`. It is read as it
//! is, at each quarter turn and a few degrees crooked, and each time the
//! words must come back where the print is. That is a property of the engine
//! as much as of this crate: it is here to say when either stops holding. A machine with no recogniser
//! (no `tesseract`, no recogniser language in Windows) skips the test and
//! says so; no word is printed or compared.
#![cfg(feature = "ocr")]

use std::path::Path;

use image::DynamicImage;
use paperpath::{
    image_ops::{
        Background,
        decode,
        rotate_degrees,
    },
    ocr::{
        OcrEngine,
        OcrOptions,
        PageText,
        availability,
        recognize,
    },
};

/// The centre of every word.
fn centres(text: &PageText) -> Vec<(f32, f32)> {
    text.words.iter().map(|word| (word.left + word.width / 2.0, word.top + word.height / 2.0)).collect()
}

/// How many of `found` lie within `reach` pixels of one of `expected`, in
/// hundredths of `found`.
fn share_near(found: &[(f32, f32)], expected: &[(f32, f32)], reach: f32) -> usize {
    let near = found.iter().filter(|at| expected.iter().any(|to| (at.0 - to.0).hypot(at.1 - to.1) <= reach)).count();
    near * 100 / found.len().max(1)
}

#[test]
#[allow(clippy::cast_precision_loss)]
fn the_engine_here_reads_a_drawn_page_whichever_way_it_lies() {
    let available = availability();
    let Some(engine) = available.engine else {
        eprintln!("no recogniser on this machine ({:?}): nothing was read", available.unavailable);
        return;
    };
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/orientation/mixed_arial.png");
    let page = decode(&std::fs::read(path).expect("the fixture")).expect("a PNG");
    let options = OcrOptions::default();
    let upright = recognize(&page, &options).expect("a reading");
    assert!(upright.words.len() > 300, "{} words", upright.words.len());
    assert!(upright.rotation.abs() < 0.5 || upright.rotation > 359.5, "{}", upright.rotation);
    let (width, height) = (page.width() as f32, page.height() as f32);
    let on_page = centres(&upright);

    // Each quarter turn: found, and every word still on its print.
    for (quarters, turned) in [(1_u8, page.rotate90()), (2, page.rotate180()), (3, page.rotate270())] {
        let turn = f32::from(quarters) * 90.0;
        let text = recognize(&turned, &options).expect("a reading");
        // Tesseract reads a page lying on one of its sides as it lies, and
        // gives the words' boxes in the image with no turn to report.
        if engine == OcrEngine::Windows {
            assert!((text.rotation - turn).abs() < 0.5, "turned {turn}: read as {}", text.rotation);
        }
        assert!(text.words.len() * 10 >= upright.words.len() * 9, "turned {turn}: {} words", text.words.len());
        let expected: Vec<(f32, f32)> = on_page
            .iter()
            .map(|&(x, y)| match quarters {
                1 => (height - y, x),
                2 => (width - x, height - y),
                _ => (y, width - x),
            })
            .collect();
        assert!(share_near(&centres(&text), &expected, 6.0) >= 90, "turned {turn}: {}%", share_near(&centres(&text), &expected, 6.0));
    }

    // Crooked by three degrees either way, on a canvas grown to hold it.
    for skew in [3.0_f32, -3.0] {
        let turned: DynamicImage = rotate_degrees(&page, skew, Background::Light);
        let text = recognize(&turned, &options).expect("a reading");
        // Tesseract loses a third of this page's words at three degrees
        // (it is drawn at about 145 dpi); what it finds must still be placed.
        let most = if engine == OcrEngine::Windows { 9 } else { 5 };
        assert!(text.words.len() * 10 >= upright.words.len() * most, "skewed {skew}: {} words", text.words.len());
        let (sin, cos) = skew.to_radians().sin_cos();
        let (new_width, new_height) = (turned.width() as f32, turned.height() as f32);
        let expected: Vec<(f32, f32)> = on_page
            .iter()
            .map(|&(x, y)| {
                let (x, y) = (x - width / 2.0, y - height / 2.0);
                (new_width / 2.0 + x * cos - y * sin, new_height / 2.0 + x * sin + y * cos)
            })
            .collect();
        assert!(share_near(&centres(&text), &expected, 6.0) >= 90, "skewed {skew}: {}%", share_near(&centres(&text), &expected, 6.0));
        // Windows' recogniser says how far the text is turned, and its
        // rectangles are then turned with it; Tesseract's are the words'
        // outer boxes in the image, with no angle.
        if engine == OcrEngine::Windows {
            let read = if text.rotation > 180.0 { text.rotation - 360.0 } else { text.rotation };
            assert!((read - skew).abs() < 0.5, "skewed {skew}: read as {read}");
        }
    }
}
