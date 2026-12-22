//! Crop, straighten and turn a scanned page.
//!
//! ```text
//! cargo run --release --example tidy -- <in> <out.png> [degrees clockwise] [deskew] [light|dark]
//! ```

use paperpath::{
    Background,
    dpi::header_dpi,
    image_ops::{Tidy, decode, estimate_skew, measure_backing, tidy_page},
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(input), Some(output)) = (args.first(), args.get(1)) else {
        eprintln!("usage: tidy <in> <out.png> [degrees clockwise] [deskew] [light|dark]");
        std::process::exit(2);
    };
    let options = Tidy {
        background: if args.iter().any(|arg| arg == "dark") {
            Background::Dark
        } else if args.iter().any(|arg| arg == "light") {
            Background::Light
        } else {
            Background::Measured
        },
        crop: true,
        deskew: args.iter().any(|arg| arg == "deskew"),
        rotate_degrees: args.get(2).and_then(|arg| arg.parse().ok()).unwrap_or(0.0),
    };
    let run = || -> Result<(), Box<dyn std::error::Error>> {
        let bytes = std::fs::read(input)?;
        let before = decode(&bytes)?;
        let skew = estimate_skew(&before);
        println!(
            "in:  {}x{}  measured skew {} deg anticlockwise (confidence {})",
            before.width(),
            before.height(),
            skew.angle_degrees,
            skew.confidence
        );
        println!("     backing {:?}", measure_backing(&before));
        let tidied = tidy_page(&bytes, header_dpi(&bytes), &options)?;
        let after = decode(&tidied)?;
        println!("out: {}x{}", after.width(), after.height());
        std::fs::write(output, tidied)?;
        Ok(())
    };
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
