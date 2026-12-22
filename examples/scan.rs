//! List scanners on every backend this platform has, or scan with one.
//!
//! ```text
//! cargo run --example scan                      # list devices and what they offer
//! cargo run --example scan -- <backend> "<device>" [source] [mode] [dpi] [out dir]
//! ```
//!
//! Scanning moves paper and writes the pages to `out dir` (default `.`) as
//! `page-N.png`.

use paperpath::{ScanRequest, backends};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(wanted) = args.first() else {
        for (name, backend) in backends() {
            println!("[{name}]");
            match backend.audit() {
                Ok(devices) => {
                    for audited in devices {
                        println!("  {:?}  ({})", audited.device.name, audited.device.display_label());
                        match audited.capabilities {
                            Some(caps) => println!(
                                "    sources {:?}\n    modes {:?}\n    resolutions {:?}",
                                caps.sources, caps.modes, caps.resolutions
                            ),
                            None => println!("    did not answer"),
                        }
                    }
                }
                Err(error) => println!("  {error}"),
            }
        }
        return;
    };

    let Some((_, backend)) = backends().into_iter().find(|(name, _)| name == wanted) else {
        eprintln!("no backend named {wanted:?} on this platform");
        std::process::exit(2);
    };
    let arg = |index: usize, default: &str| args.get(index).cloned().unwrap_or_else(|| default.to_owned());
    let request = ScanRequest {
        device: arg(1, ""),
        source: arg(2, ""),
        mode: arg(3, "Color"),
        resolution: arg(4, "300").parse().unwrap_or(300),
    };
    let out = std::path::PathBuf::from(arg(5, "."));
    match backend.acquire(&request) {
        Ok(pages) => {
            for (index, page) in pages.iter().enumerate() {
                let path = out.join(format!("page-{}.png", index + 1));
                match std::fs::write(&path, &page.bytes) {
                    Ok(()) => println!("{} ({} bytes, {:?} dpi)", path.display(), page.len(), page.delivered_dpi),
                    Err(error) => eprintln!("{}: {error}", path.display()),
                }
            }
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}
