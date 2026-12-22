//! Run one acquisition against a named device and report what came back.
//!
//! Bring-up tool. Reports byte counts, a content hash, and an approximate ink
//! fraction — never image content — so it is safe to run against a real
//! document.
//!
//! ```text
//! cargo run --example wia_scan -- "<device id>" [duplex|front] [dpi] [Color|Gray|Lineart]
//! ```
//!
//! With no arguments it lists the ids the probe found, so the two examples
//! chain naturally.
//!
//! ## Why it hashes
//!
//! A duplex pass returning two pages does not by itself prove two *different*
//! sides were captured — on blank paper, capturing the front twice looks
//! identical. Comparing hashes settles it: distinct hashes mean distinct
//! images. Load a sheet with different content on each side to make the test
//! meaningful.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{
        Hash,
        Hasher,
    },
};

/// A short content fingerprint. Not cryptographic — this only has to
/// distinguish two scans of the same physical sheet.
fn fingerprint(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Roughly how much of the page carries ink.
///
/// Decodes the PNG and counts pixels meaningfully darker than paper-white — a
/// good enough proxy to tell a printed side from a blank one, and enough to
/// show that a duplex pass captured two *different* sides. It reveals nothing
/// about what is on the page.
///
/// An earlier version counted dark bytes in the raw BMP payload without
/// decoding. That stopped meaning anything the moment pages became PNG, since
/// compressed bytes have no relationship to pixel values.
fn ink_fraction(bytes: &[u8]) -> f64 {
    let Ok(image) = image::load_from_memory_with_format(bytes, image::ImageFormat::Png) else {
        return 0.0;
    };
    let gray = image.to_luma8();
    let total = gray.as_raw().len();
    if total == 0 {
        return 0.0;
    }
    let dark = gray.as_raw().iter().filter(|level| **level < 200).count();
    #[expect(
        clippy::cast_precision_loss,
        reason = "a ratio for human eyes; the counts are far below f64's exact range"
    )]
    {
        dark as f64 / total as f64
    }
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug")).init();

    let args: Vec<String> = std::env::args().skip(1).collect();

    let Some(device_id) = args.first() else {
        println!("usage: scan -- \"<device id>\" [duplex|front] [dpi]\n");
        match paperpath::wia::list_devices() {
            Ok(devices) => {
                println!("available ids:");
                for device in devices {
                    println!("  {}   {}", device.id, device.display_label());
                }
            }
            Err(err) => println!("could not list devices: {err}"),
        }
        return;
    };

    let source = match args.get(1).map(String::as_str) {
        Some("front") => "ADF Front",
        _ => "ADF Duplex",
    };
    let resolution: u32 = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(300);
    let mode = args.get(3).cloned().unwrap_or_else(|| "Color".to_owned());

    let request = paperpath::wia::WiaRequest {
        device_id: device_id.clone(),
        source: source.to_owned(),
        mode: mode.clone(),
        resolution,
    };

    println!("scanning: source={source} dpi={resolution} mode={mode}");
    match paperpath::wia::acquire(&request) {
        Ok(pages) => {
            println!("\n{} page(s)", pages.len());
            let mut prints = Vec::new();
            for (index, page) in pages.iter().enumerate() {
                let print = fingerprint(&page.bytes);
                prints.push(print);
                println!(
                    "  page {}: {:>10} bytes  hash {print:016x}  ink {:>6.2}%  {}",
                    index + 1,
                    page.bytes.len(),
                    ink_fraction(&page.bytes) * 100.0,
                    page.content_type
                );
            }

            // The verdict the operator actually wants. Worded for the mode
            // actually requested: claiming "duplex captured different sides"
            // after a single-sided scan is simply false, and a diagnostic that
            // overstates its own result is worse than none.
            if prints.len() >= 2 {
                let distinct: std::collections::HashSet<&u64> = prints.iter().collect();
                println!();
                if distinct.len() == prints.len() {
                    if source.contains("Duplex") {
                        println!("every page is a distinct image — duplex captured different sides");
                    } else {
                        println!("every page is a distinct image — no sheet was captured twice");
                    }
                } else {
                    println!(
                        "WARNING: only {} distinct image(s) among {} pages — a page was captured twice",
                        distinct.len(),
                        prints.len()
                    );
                }
            }
        }
        Err(err) => println!("scan failed: {err}"),
    }
}
