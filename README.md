# paperpath

Drive document scanners directly from Rust, without vendor software:

| Backend | Platform | How | Type |
|---|---|---|---|
| WIA 2.0 | Windows | COM, in-process | `WiaBackend` |
| TWAIN | Windows, 64-bit | `TWAINDSM.dll`, in-process | `TwainBackend` |
| SANE | Linux and other Unix | the `scanimage` command-line tool | `SaneCliBackend` |

All three implement one small blocking trait, `ScannerBackend`: list devices,
read what a device offers, acquire pages. They share a vocabulary (sources
`Flatbed` / `ADF Front` / `ADF Duplex`, modes `Lineart` / `Gray` / `Color`,
resolution in dpi) and every page comes back as PNG bytes with the resolution
it was actually delivered at.

```rust,no_run
use paperpath::{ScanRequest, default_backend};

let backend = default_backend();
let devices = backend.list_devices()?;
let device = &devices[0];
let caps = backend.capabilities(&device.name)?;

let pages = backend.acquire(&ScanRequest {
    device: device.name.clone(),
    source: caps.duplex_source().or(caps.simplex_source()).unwrap_or_default().to_owned(),
    mode: caps.preferred_capture_mode().unwrap_or("Color").to_owned(),
    resolution: caps.preferred_resolution().unwrap_or(300),
})?;
for (index, page) in pages.iter().enumerate() {
    std::fs::write(format!("page-{index}.png"), &page.bytes)?;
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

`default_backend()` is WIA on Windows and SANE elsewhere. `backends()` returns
all of them by name, for a scanner whose WIA driver is missing but whose TWAIN
driver works. A device name belongs to the backend that listed it.

`cargo run --example scan` lists every scanner each backend can see.

## Things to know before depending on it

* **Every call blocks** for as long as the hardware takes, which is seconds per
  page and can be a minute or more for an unreachable network device. Call from
  a worker thread. `ScannerBackend::audit` lists devices and probes each one
  under a deadline.
* **Build it optimized, even in dev.** The image codecs compile at this
  crate's optimization level, and transcoding a 300 dpi page takes seconds
  unoptimized against a fraction of a second optimized. Profile overrides do
  not travel with a dependency, so add this to your own `Cargo.toml`:

  ```toml
  [profile.dev.package.paperpath]
  opt-level = 2
  ```
* **An empty list means "the driver did not say"**, not "nothing is
  supported". The helpers on `ScannerCapabilities` fall back and snap a
  requested mode or resolution to one the device accepts.
* **No scan area.** `ScanRequest` has no geometry on purpose: shortening the
  scan length below the media jams rigid cards in sheet-fed scanners. Crop
  afterwards with `image_ops` (below).
* **Pages are not `Serialize`** and nothing here writes them to disk, with one
  exception: `scanimage` can only deliver a duplex batch as files, so the SANE
  backend uses a scratch directory on a memory-backed filesystem (`/dev/shm`),
  checks that it really is one, and removes it on every path.
* **`unsafe` lives here** (COM for WIA, a DLL entry point for TWAIN) so that
  an application can keep `unsafe_code = "deny"`.

## Tidying a page

A sheet-fed scanner pads a short sheet out to its full scan length, and pages
go in crooked or upside down. `paperpath::image_ops` fixes that after capture:

```rust,no_run
use paperpath::image_ops::{Tidy, tidy_page};
# let page: paperpath::ScannedPage = todo!();
let png = tidy_page(&page.bytes, page.delivered_dpi, &Tidy {
    deskew: true,           // straighten a measured skew
    rotate_degrees: 180.0,  // then turn it, clockwise, by any angle
    ..Tidy::default()       // crop to the document, measuring the backing
})?;
# Ok::<(), paperpath::image_ops::ImageOpError>(())
```

The pieces are public too: `crop_to_document`, `rotate` (lossless quarter
turns), `rotate_degrees` (any angle), `estimate_skew`, `deskew_document` and
`estimate_orientation`. By default the crop measures the scanner's backing from the frame's own side
edges, whatever colour it is, boxes the sheet that stands out from it, and
drops the flat-coloured rows a driver pads a short sheet with. `Background`
also has `Light` (trim to what is not white) and `Dark` (a light document on
black) for when you know the scanner and want that rule only.

## From frames to pages

`acquire` returns what the scanner delivered. `paperpath::capture::prepare`
is the rest of the job, as one call on plain data: decode, settle the
scanner's backing (once for a card, so both sides are treated alike), trim,
measure a skew and an orientation to offer, measure print for blank-side
detection, decide whether a gray page's paper can be whitened, and build a
thumbnail.

```rust,no_run
use paperpath::capture::{CaptureOptions, prepare};
# let pages: Vec<paperpath::ScannedPage> = todo!();
let capture = prepare(pages, &CaptureOptions::default());
for page in &capture.pages {
    println!("{:?} px, blank: {}", page.pixel_size, page.looks_blank());
}
```

`image_ops` also has the later steps: `bake_page_whitened` applies a
whitening level, a straighten and a quarter turn to a kept page and picks the
smaller of PNG and JPEG for a large one, and `inspect_rgba` renders the same
result small for showing first.

`paperpath::pdf::pages_to_pdf` writes pages as one PDF, an image a page at the
size its resolution says, for sending or printing. A
page is stored as a JPEG at quality 80 where that is smaller (three colour
pages at 300 dpi are over 20 MB lossless and about 3 MB this way); a page that
is already a JPEG, and a one-bit page, go in as they are. `pages_to_pdf_with`
takes `PdfOptions` for the rest:

```rust,no_run
use paperpath::pdf::{PdfCompression, PdfDate, PdfOptions, pages_to_pdf_with};
# let pages: Vec<paperpath::ScannedPage> = todo!();
let mut options = PdfOptions::default();
options.compression = PdfCompression::Lossless; // or Jpeg { quality: 60 }
options.max_dpi = Some(300); // a 600 dpi page is stored with half the pixels each way
options.info.title = Some("Referral".to_owned());
options.info.created = PdfDate::utc(2026, 12, 23, 14, 30, 0);
let pdf = pages_to_pdf_with(&pages, &options)?;
# Ok::<(), paperpath::pdf::PdfError>(())
```

The file names `paperpath` as its producer and says nothing else about itself
unless `PdfOptions::info` is filled in.

`options.conformance = PdfConformance::PdfA2b` writes a PDF/A-2b file for
keeping: the same pages, plus an XMP packet, an sRGB output intent (a 456-byte
CC0 profile from [Compact ICC Profiles](https://github.com/saucecontrol/Compact-ICC-Profiles))
and a file identifier worked out from the content, about 1.7 KB in all. What
was validated: ten files written from drawn test pages (gray, colour and
one-bit; stored as JPEG, losslessly, and as JPEGs placed unchanged; one page
and several mixed; with and without document information, including
non-ASCII text) and two written from 300 dpi scans passed veraPDF 1.30.4's
PDF/A-2b profile. That check is run by hand and is not part of `cargo test`:
validate your own output where conformance is relied on.

## A searchable PDF

`pdf::searchable_pdf` writes the same file with each page's words as
invisible text over its image, so a PDF reader can find and select them:

```rust,no_run
use paperpath::{ocr::OcrOptions, pdf::{PageSearch, PdfOptions, searchable_pdf}};
# let pages: Vec<paperpath::ScannedPage> = todo!();
let made = searchable_pdf(&pages, &PdfOptions::default(), &OcrOptions::default())?;
for (number, page) in made.pages.iter().enumerate() {
    if let PageSearch::NotRead(reason) = page {
        println!("page {} is not searchable: {reason}", number + 1);
    }
}
std::fs::write("scan.pdf", &made.pdf)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

**The text is for search only.** It is what a recogniser made of the page,
and recognisers are wrong most often where it matters: on drawn test pages
Windows' recogniser read `ICD-10` as `ICD-IO` and `E11.9` as `El 1.9` in
every font and `10 mg` as `IO mg` in one, and Tesseract read `E11.9` as
`H11.9` in another. Take no name,
date, dose, code or amount from it. It also makes whatever is on the page
copyable by anyone the file is sent to.

Where the words come from (`paperpath::ocr`, feature `ocr`; nothing is
bundled):

| Platform | Engine | When it is missing |
|---|---|---|
| Windows 10 and 11 | `Windows.Media.Ocr`, built in; reads the languages Windows has recognisers for | `OcrError::NoLanguage`, or `EngineMissing` if the component cannot be started |
| Linux, other Unix | the `tesseract` program on `PATH` (`tesseract-ocr` and a language package); the page goes to it on standard input and never to a disk | `OcrError::EngineMissing` |
| wasm, or without the feature | none | `OcrError::NotAvailable` |

A page that cannot be read is still written, as its image, and
`SearchablePdf::pages` says which and why; a missing recogniser never fails
the file. `ocr::availability()` says beforehand what there is.
`ocr::recognize` reads one image, and `pdf::pages_to_pdf_with_text` writes
words from any source (`PageText`, `Word`: text and a rectangle in the page
image's pixels). The words always come back in the given image's own frame:
a page that had to be made smaller, straightened or turned to be read has its
rectangles put back, with `PageText::rotation` for the writer.

Things to know:

* **Microsoft documents `Windows.Media.Ocr` as supported only for packaged
  (MSIX) desktop apps.** This crate calls it from an ordinary program, which
  works on the Windows 11 it was tried on and in Microsoft's own Rust sample,
  and is not what the documentation promises.
* **Neither engine says a page is upside down**; it returns rubbish. By
  default (`OcrOptions::detect_orientation`) the busiest third of the page is
  read again upside down, and a page that reads thinly is read on its sides,
  and the best reading is kept. On 28 drawn pages at each of the four turns
  Windows' recogniser found the turn every time; with Tesseract every
  upside-down page was found and no upright page was turned (a page on its
  side Tesseract reads as it lies). It adds about half a reading to an
  upright page: switch it off for pages already known to be upright.
* **Straighten a crooked page first on Linux.** Windows' recogniser read
  pages turned 1.5 and 3 degrees as well as straight ones and its words were
  placed within half a point; Tesseract lost a third of the words on one of
  three such pages.
* **Time and size**, a letter page of 350 words at 300 dpi: about 0.45 s more
  with Windows' recogniser and 2.1 to 2.8 s more with Tesseract 5.5; the text
  adds about 8 KB to a one-page file (3.4 KB for the font and its maps, once
  a file, and about 13 bytes a word).
* The two engines read differently, so the same scan made searchable on two
  platforms does not hold the same words.

What was checked, on pages drawn for the purpose (Arial, Times New Roman and
Courier New at 9, 11 and 14 pt; prose, numbers, dates, drug lines and codes):
words given to the writer came back from pypdf, Poppler, xpdf and
Ghostscript, at the positions given, upright and at each quarter turn; the
PDF/A-2b files passed veraPDF 1.30.4; and of the words drawn, the share
pypdf found in the finished file was 97% with Windows' recogniser (88% for
9 pt at 200 dpi, where thin Courier New breaks up) and 99% or more at every
size with Tesseract 5.5.0, which was run in a Debian 13 container and on no
other Linux. Nothing was measured on
handwriting, stamps, faxes or forms, in any language but English, or on any
Windows but one Windows 11 machine.

## Reading a license

With the `license` feature, a card capture reads the PDF417 barcode on a
driver's license or identity card and parses the AAMVA record in it
(`paperpath::license`). The read also says which way up the card went in, so
`prepare` stores both sides upright and takes a picture from the card's face.
A record is advisory, for a person to confirm, and prints no values under
`{:?}`.

## Remembering a scanner

`paperpath::profile::ScanProfile` is a stored choice of device and options.
It seeds what is unset from what the device offers, never choosing a one-bit
mode, and moves a stored mode or resolution the device no longer accepts onto
one it does, reporting the move.

## Not blocking, and not waiting for ever

`paperpath::worker::ScanWorker` runs one audit or acquisition at a time on its
own thread and is polled for the answer. A job can carry a deadline: when it
passes, or the job is abandoned, the worker stops waiting and is free for the
next job. It can also ask the backend to stop the scan (`cancel_scans`), which
is off by default because drivers differ: over WIA an Ambir nScan 690gt
stopped and answered again four seconds later, while an Epson ES-400 scanned
its sheet to the end regardless and, once in two tries, then refused every
scan until it was power-cycled. No cancel reaches a driver that has hung.

## What has actually been run on hardware

This crate was extracted from a clinic's front-desk application. It is honest
about being young:

| Backend | Devices | Notes |
|---|---|---|
| WIA | Epson ES-400, ES-500W; Brother MFC-L2820DW, ADS-2700W; Ambir nScan 690gt | Run against these. The transfer item is the first transferable one whatever source is named. |
| SANE (`scanimage`) | Epson ES-400 (`epsonds`), Brother MFC-L2820DW (`airscan`/`escl`) | Run against these on Debian-family Linux. Needs `sane-utils` on `PATH`. Capabilities are the default source's. Not a `libsane` binding. |
| TWAIN | Ambir nScan 690gt, 64-bit data source, `TWAINDSM.dll` 2.1.4 | Enumerate, capabilities, and memory-transfer acquisition in Lineart, Gray, Color and one-pass duplex have run through the protocol layer. **The PNG encoding step and `TwainBackend` are new and have only been tested against synthetic pages.** Never run: the legacy `twain_32.dll`, any other device, the driver's own UI, jam and offline paths. |

Not here: 32-bit TWAIN (the module only builds for 64-bit targets, a 64-bit
process cannot load a 32-bit-only data source, and there is no broker to
bridge that), macOS, eSCL, and a `saned`
network client. Cancelling a scan in progress is WIA only.

Known limits, none of them fixed by packaging this as a crate:

* **One capability list per device**, not per source. A flatbed and a feeder
  on one device may accept different resolutions; the list is one item's.
* **WIA drives the first transferable item** whatever source the request
  names, so `Flatbed` and `ADF Duplex` can reach the same item.
* **The SANE capability probe names no `--source`**, so it reads the default
  source's options. Unverified against a driver that narrows them per source.
* **Cancelling a scan in progress is WIA-only and depends on the driver**
  (`acquire_cancellable`): one driver stops, another finishes its page first
  and may need a power cycle afterwards. TWAIN and SANE run to their own end;
  SANE kills its `scanimage` child after ten minutes. `ScanWorker`'s deadline
  and abandon free the application either way.
* **A SANE audit is sequential** and its device listing is the floor of every
  search: around ten seconds with four devices on the machine it was measured
  on. A probe already running when the audit budget is spent is let finish.
* **`scanimage -A` can list an option the hardware has switched off**, which
  `--help` hid; such a value is snapped rather than sent, but it is offered.
* **`image_ops::decode` reads what this crate's `image` features cover**: PNG,
  JPEG and BMP. Enable more in your own manifest if you feed it other formats.

The TWAIN protocol logic is written against a trait and tested on every host
with a scripted fake source manager, so `cargo test` exercises it on Linux too.

## The TWAIN header

`src/twain/abi.rs` is generated by `tools/gen_twain_abi.py` from `twain.h`
version 2.4, published by the TWAIN Working Group
(<https://github.com/twain/twain-specification>). The constants and structure
layouts are theirs, and the header carries the Working Group's copyright
notices.

## License

Licensed under either of Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
or MIT license ([LICENSE-MIT](LICENSE-MIT)) at your option.

Two small files by others are embedded in `src/pdf.rs` and go into the PDFs
it writes:

* The glyphless font of a text layer is `tessdata/pdf.ttf` from
  [Tesseract OCR](https://github.com/tesseract-ocr/tesseract), unchanged:
  copyright Google Inc., licensed under the Apache License, Version 2.0, a
  copy of which is [LICENSE-APACHE](LICENSE-APACHE). Tesseract ships no
  NOTICE file.
* The sRGB profile of a PDF/A file is `sRGB-v2-micro.icc` from
  [Compact ICC Profiles](https://github.com/saucecontrol/Compact-ICC-Profiles),
  released under CC0 1.0.
