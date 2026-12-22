//! Hardware bring-up probe. One stage per process, everything on the main thread.
//!
//! ```text
//! cargo run --example twain_probe -- list
//! cargo run --example twain_probe -- caps "<device id>"
//! cargo run --example twain_probe -- scan "<device id>" <Lineart|Gray|Color> <dpi> <out dir> [source name]
//! cargo run --example twain_probe -- api  "<device id>" <Lineart|Gray|Color> <dpi>
//! ```
//!
//! Not a test: it talks to whatever TWAIN sources are installed on this machine,
//! and `scan` moves paper. `scan` drives the crate's own `Session` through a
//! recording wrapper, so every triplet is printed with its return and condition
//! code and every raw strip is written to `<out dir>` *before* assembly - a
//! page that fails to assemble can be replayed without feeding paper again.
//! `api` calls the three public functions exactly as an application would.
//!
//! **`scan` writes page pixels to disk.** Point it at a scratch directory and
//! delete the output; never at anything that syncs.

#[cfg(windows)]
mod probe {
    use std::fmt::Write as _;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use paperpath::twain::dsm::native::WindowsDsm;
    use paperpath::twain::dsm::{DsmEntry, Item, Reply, Session, Triplet};
    use paperpath::twain::transfer::TransferredImage;
    use paperpath::twain::{TwainError, TwainRequest, abi, condition_name, device_ids, return_name};

    /// Wraps the real DSM and prints every exchange.
    struct Recorder {
        inner: WindowsDsm,
        dump: Option<PathBuf>,
        strips: usize,
        index: String,
    }

    impl DsmEntry for Recorder {
        fn exchange(&mut self, triplet: Triplet, item: Item) -> (Reply, Item) {
            let sent = brief(&item);
            let (reply, item) = self.inner.exchange(triplet, item);
            println!(
                "  [{:#06x}/{:#06x}/{:#06x}] {sent} -> {} {} | {}",
                triplet.dg,
                triplet.dat,
                triplet.msg,
                return_name(reply.rc),
                if reply.rc == abi::TWRC_FAILURE {
                    condition_name(reply.cc)
                } else {
                    ""
                },
                brief(&item),
            );
            if let (Item::MemXfer(xfer), Some(dir)) = (&item, &self.dump)
                && matches!(reply.rc, abi::TWRC_SUCCESS | abi::TWRC_XFERDONE)
            {
                let written = usize::try_from(xfer.bytes_written).unwrap_or(0).min(xfer.buffer_len);
                // SAFETY: `buffer` is the transfer loop's own strip buffer, valid
                // for `buffer_len` bytes, and `written` is clamped to that.
                let bytes = unsafe { std::slice::from_raw_parts(xfer.buffer, written) };
                let _ = std::fs::write(dir.join(format!("strip_{:05}.bin", self.strips)), bytes);
                let _ = writeln!(
                    self.index,
                    "{} rc={} compression={} bytes_per_row={} columns={} rows={} x={} y={} written={}",
                    self.strips,
                    return_name(reply.rc),
                    xfer.compression,
                    xfer.bytes_per_row,
                    xfer.columns,
                    xfer.rows,
                    xfer.x_offset,
                    xfer.y_offset,
                    xfer.bytes_written
                );
                self.strips += 1;
            }
            if let (Item::ImageInfo(info), Some(_)) = (&item, &self.dump) {
                let _ = writeln!(self.index, "imageinfo {info:?}");
            }
            (reply, item)
        }

        fn last_condition(&mut self) -> u16 {
            self.inner.last_condition()
        }

        fn wait_transfer_ready(&mut self, timeout: Duration) -> Result<(), TwainError> {
            let started = std::time::Instant::now();
            let outcome = self.inner.wait_transfer_ready(timeout);
            println!("  [wait for MSG_XFERREADY] {:?} after {:?}", outcome, started.elapsed());
            outcome
        }
    }

    /// A one-line description of a payload that never prints pixel data.
    fn brief(item: &Item) -> String {
        match item {
            Item::MemXfer(x) => format!(
                "MemXfer{{bpr={} cols={} rows={} y={} written={}}}",
                x.bytes_per_row, x.columns, x.rows, x.y_offset, x.bytes_written
            ),
            other => {
                let text = format!("{other:?}");
                if text.len() > 260 {
                    format!("{}...", &text[..260])
                } else {
                    text
                }
            }
        }
    }

    fn open(dump: Option<PathBuf>) -> Result<Session<Recorder>, TwainError> {
        let inner = WindowsDsm::load()?;
        println!("loaded {}", inner.module_name);
        let mut session = Session::new(Recorder {
            inner,
            dump,
            strips: 0,
            index: String::new(),
        });
        session.open_dsm(0)?;
        Ok(session)
    }

    fn open_source(session: &mut Session<Recorder>, id: &str) -> Result<(), TwainError> {
        let identities = session.enumerate()?;
        let ids = device_ids(&identities);
        let index = ids.iter().position(|known| known == id).ok_or(TwainError::DeviceNotFound)?;
        println!("opening {:?}", identities[index]);
        session.open_source(index, &identities[index])
    }

    pub fn list() -> Result<(), TwainError> {
        let mut session = open(None)?;
        let outcome = session.enumerate();
        session.teardown();
        let identities = outcome?;
        for (identity, id) in identities.iter().zip(device_ids(&identities)) {
            println!("id={id:?} {identity:?}");
        }
        Ok(())
    }

    pub fn caps(id: &str) -> Result<(), TwainError> {
        let mut session = open(None)?;
        let outcome = (|| {
            open_source(&mut session, id)?;
            let summary = session.capabilities()?;
            println!("== TwainCapabilities: {summary:?}");
            let extra: [(&str, u16); 21] = [
                ("ICAP_XFERMECH", abi::ICAP_XFERMECH),
                ("ICAP_UNITS", abi::ICAP_UNITS),
                ("ICAP_PIXELTYPE", abi::ICAP_PIXELTYPE),
                ("ICAP_BITDEPTH", abi::ICAP_BITDEPTH),
                ("ICAP_COMPRESSION", abi::ICAP_COMPRESSION),
                ("ICAP_XRESOLUTION", abi::ICAP_XRESOLUTION),
                ("ICAP_YRESOLUTION", abi::ICAP_YRESOLUTION),
                ("ICAP_XNATIVERESOLUTION", abi::ICAP_XNATIVERESOLUTION),
                ("ICAP_SUPPORTEDSIZES", abi::ICAP_SUPPORTEDSIZES),
                ("ICAP_PHYSICALWIDTH", abi::ICAP_PHYSICALWIDTH),
                ("ICAP_PHYSICALHEIGHT", abi::ICAP_PHYSICALHEIGHT),
                ("ICAP_UNDEFINEDIMAGESIZE", abi::ICAP_UNDEFINEDIMAGESIZE),
                ("CAP_XFERCOUNT", abi::CAP_XFERCOUNT),
                ("CAP_UICONTROLLABLE", abi::CAP_UICONTROLLABLE),
                ("CAP_DEVICEONLINE", abi::CAP_DEVICEONLINE),
                ("CAP_FEEDERENABLED", abi::CAP_FEEDERENABLED),
                ("CAP_FEEDERLOADED", abi::CAP_FEEDERLOADED),
                ("CAP_PAPERDETECTABLE", abi::CAP_PAPERDETECTABLE),
                ("CAP_AUTOFEED", abi::CAP_AUTOFEED),
                ("CAP_DUPLEX", abi::CAP_DUPLEX),
                ("CAP_INDICATORS", abi::CAP_INDICATORS),
            ];
            for (name, cap) in extra {
                println!("== {name}: {:?}", session.get_capability(cap));
            }
            // The source's own error channel, with no paper involved: things
            // this device should refuse, to see that the condition code that
            // comes back is the source's specific one and not TWCC_BUMMER.
            for (name, cap) in [
                ("CAP_BATTERYMINUTES", abi::CAP_BATTERYMINUTES),
                ("ICAP_FLASHUSED2", abi::ICAP_FLASHUSED2),
                ("CAP_PRINTER", abi::CAP_PRINTER),
            ] {
                println!("== refuse? {name}: {:?}", session.get_capability(cap));
            }
            println!(
                "== refuse? ICAP_XRESOLUTION = 123: {:?}",
                session.set_capability(
                    abi::ICAP_XRESOLUTION,
                    paperpath::twain::TwValue::Fixed(paperpath::twain::TwFix32 { whole: 123, frac: 0 }),
                )
            );
            Ok(())
        })();
        session.teardown();
        outcome
    }

    pub fn scan(id: &str, mode: &str, dpi: u32, out: &Path, source: &str) -> Result<(), TwainError> {
        let _ = std::fs::create_dir_all(out);
        let mut session = open(Some(out.to_path_buf()))?;
        let request = TwainRequest {
            device_id: id.to_owned(),
            source: source.to_owned(),
            mode: mode.to_owned(),
            resolution: dpi,
        };
        let outcome = (|| {
            open_source(&mut session, id)?;
            session.acquire_images(&request, Duration::from_secs(60))
        })();
        session.teardown();
        let _ = std::fs::write(out.join("strips.txt"), &session.dsm().index);
        let pages = outcome?;
        for (number, page) in pages.iter().enumerate() {
            let path = out.join(format!("page_{number}.bmp"));
            println!(
                "page {number}: {:?} dpi={:?} strips={} bytes={} -> {}",
                page.image,
                paperpath::twain::fix32_to_f64(page.info.x_resolution),
                page.strips,
                page.bytes.len(),
                path.display()
            );
            match bmp(page) {
                Some(bytes) => {
                    let _ = std::fs::write(&path, bytes);
                }
                None => println!("  (no BMP writer for this pixel layout)"),
            }
        }
        Ok(())
    }

    /// A bottom-up Windows BMP of an uncompressed chunky 1-, 8- or 24-bit page.
    /// Lives here, not in the crate: the crate's own answer is PNG and it has
    /// deliberately not taken a codec dependency yet.
    fn bmp(page: &TransferredImage) -> Option<Vec<u8>> {
        let image = page.image;
        if image.compression != abi::TWCP_NONE || image.planar {
            return None;
        }
        let bits = image.bits_per_pixel;
        let palette: Vec<[u8; 4]> = match bits {
            1 => vec![[0, 0, 0, 0], [255, 255, 255, 0]],
            8 => (0..=255u8).map(|v| [v, v, v, 0]).collect(),
            24 => Vec::new(),
            _ => return None,
        };
        let row = image.bytes_per_row();
        let stride = row.div_ceil(4) * 4;
        let header = 14 + 40 + palette.len() * 4;
        let total = header + stride * image.length;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let dpm = (paperpath::twain::fix32_to_f64(page.info.x_resolution) / 0.0254).round() as u32;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&u32::try_from(total).ok()?.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&u32::try_from(header).ok()?.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&i32::try_from(image.width).ok()?.to_le_bytes());
        out.extend_from_slice(&i32::try_from(image.length).ok()?.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&u16::try_from(bits).ok()?.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&u32::try_from(stride * image.length).ok()?.to_le_bytes());
        out.extend_from_slice(&dpm.to_le_bytes());
        out.extend_from_slice(&dpm.to_le_bytes());
        out.extend_from_slice(&u32::try_from(palette.len()).ok()?.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        for entry in &palette {
            out.extend_from_slice(entry);
        }
        for y in (0..image.length).rev() {
            let line = page.bytes.get(y * row..(y + 1) * row)?;
            if bits == 24 {
                // TWAIN delivers RGB; BMP stores BGR.
                for [r, g, b] in line.as_chunks::<3>().0 {
                    out.extend_from_slice(&[*b, *g, *r]);
                }
            } else {
                out.extend_from_slice(line);
            }
            out.resize(out.len() + (stride - row), 0);
        }
        Some(out)
    }

    pub fn api(id: &str, mode: &str, dpi: u32) {
        println!("list_devices() = {:?}", paperpath::twain::list_devices());
        let caps = paperpath::twain::capabilities(id);
        println!("capabilities({id:?}) = {caps:?}");
        let request = TwainRequest {
            device_id: id.to_owned(),
            source: caps
                .ok()
                .and_then(|caps| caps.sources.first().cloned())
                .unwrap_or_default(),
            mode: mode.to_owned(),
            resolution: dpi,
        };
        println!("request = {request:?}");
        match paperpath::twain::acquire(&request) {
            Ok(pages) => println!("acquire() = Ok({} pages)", pages.len()),
            Err(error) => println!("acquire() = Err({error:?})"),
        }
    }
}

#[cfg(windows)]
fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |index: usize| args.get(index).cloned().unwrap_or_default();
    let dpi = arg(3).parse().unwrap_or(0);
    let outcome = match arg(0).as_str() {
        "list" => probe::list(),
        "caps" => probe::caps(&arg(1)),
        "scan" => probe::scan(&arg(1), &arg(2), dpi, std::path::Path::new(&arg(4)), &arg(5)),
        "api" => {
            probe::api(&arg(1), &arg(2), dpi);
            Ok(())
        }
        other => {
            println!("unknown stage {other:?}");
            Ok(())
        }
    };
    println!("stage result: {outcome:?}");
}

#[cfg(not(windows))]
fn main() {
    println!("twain_probe only does anything on Windows");
}
