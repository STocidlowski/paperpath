//! Start a WIA scan and cancel it part-way, to see what the driver does.
//!
//! ```text
//! cargo run --release --example wia_cancel -- "<device id>" <source> <mode> <dpi> <cancel after ms>
//! ```
//!
//! Moves paper. Prints how long the scan ran, how the cancel was answered, and
//! whether the scanner answers a capability read straight afterwards.

use std::time::{Duration, Instant};

use paperpath::{
    backend::CancelToken,
    wia::{WiaRequest, acquire_cancellable, capabilities},
};

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [device, source, mode, dpi, after] = args.as_slice() else {
        eprintln!("usage: wia_cancel <device id> <source> <mode> <dpi> <cancel after ms>");
        std::process::exit(2);
    };
    let request = WiaRequest {
        device_id: device.clone(),
        source: source.clone(),
        mode: mode.clone(),
        resolution: dpi.parse().unwrap_or(300),
    };
    let after = Duration::from_millis(after.parse().unwrap_or(1500));
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let started = Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(after);
        println!("[{:>6} ms] cancelling", started.elapsed().as_millis());
        trigger.cancel();
    });
    let outcome = acquire_cancellable(&request, &cancel);
    let returned = started.elapsed().as_millis();
    match &outcome {
        Ok(pages) => println!("[{returned:>6} ms] finished with {} page(s): the cancel came too late", pages.len()),
        Err(error) => println!("[{returned:>6} ms] returned: {error}"),
    }
    let probe = Instant::now();
    match capabilities(device) {
        Ok(caps) => println!("[{:>6} ms] the scanner answers again: {:?}", probe.elapsed().as_millis(), caps.resolutions),
        Err(error) => println!("[{:>6} ms] the scanner does not answer: {error}", probe.elapsed().as_millis()),
    }
}
