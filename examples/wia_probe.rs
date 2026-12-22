//! Print every scanner WIA can see, and what each says it can do.
//!
//! Bring-up and field-diagnosis tool: run it on a workstation to check whether
//! an application will be able to see that machine's scanners at all.
//!
//! ```text
//! cargo run --example wia_probe
//! ```

fn main() {
    // `RUST_LOG=debug` also dumps each device's child-item tree, which is what
    // shows how a duplex feeder is actually modelled.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug")).init();

    match paperpath::wia::list_devices() {
        Err(err) => println!("could not list devices: {err}"),
        Ok(devices) => {
            println!("{} device(s)\n", devices.len());
            for device in &devices {
                println!("{}", device.display_label());
                println!("  id:           {}", device.id);
                println!("  manufacturer: {}", device.manufacturer);
                println!("  description:  {}", device.description);

                match paperpath::wia::capabilities(&device.id) {
                    Ok(caps) => {
                        println!("  sources:      {:?}", caps.sources);
                        println!("  duplex:       {}", caps.supports_duplex());
                        println!("  modes:        {:?}", caps.modes);
                        println!("  optical dpi:  {}", caps.optical_dpi);
                        println!("  resolutions:  {:?}", caps.resolutions);
                    }
                    Err(err) => println!("  capabilities: unavailable — {err}"),
                }
                println!();
            }
        }
    }
}
