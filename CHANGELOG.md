# Changelog

## Unreleased

- `image_ops`: reading images that did not come from a scanner
  (`decode_oriented`, `probe`, `flatten_on_white`, `resize_to`, `has_colour`),
  `encode_rendered_page`, and `ink_to_gray_png` for a mark such as a
  signature.
- Feature `webp`: decode WebP as well.
- `pdf`: `pages_to_pdf` writes scanned pages as one PDF, an image a page,
  each the size its resolution says. No text layer. A page is stored as a
  JPEG at quality 80 when that is smaller than storing it losslessly; a page
  that is already a JPEG, and a one-bit page, are placed as they are.
  A JPEG whose EXIF says to turn it is decoded and turned, a PNG with a
  transparent colour (`tRNS`) is put on white, and only baseline, extended
  sequential and progressive JPEGs are placed undecoded.
  `pages_to_pdf_with` takes `PdfOptions`: `PdfCompression::Lossless` or
  another JPEG quality, `max_dpi` to store a finer scan with fewer pixels,
  and `PdfInfo` for a title, author, subject, keywords and creation date
  (`PdfDate`). The file names `paperpath` and its version as its producer.
- `pdf`: `PdfOptions::conformance`, and `PdfConformance::PdfA2b` to write a
  PDF/A-2b file: an XMP packet that agrees with the document information, an
  sRGB output intent (an embedded 456-byte CC0 profile), a file identifier
  worked out from the content, and a PDF 1.7 header. The same input gives the
  same bytes. A page under 3 or over 14,400 points a side is
  `PdfError::PageSize`. Files from drawn test pages and from scans pass veraPDF 1.30.4; the
  check is not automated. A plain file's bytes are unchanged.
- `pdf`: `pages_to_pdf_with_text` writes each page's words (`PageText`,
  `Word`: text and a rectangle in the page image's pixels, with a rotation
  for the page) as invisible text over the image, so the file can be searched.
  For search only. The font is Tesseract's 572-byte glyphless `pdf.ttf`
  (Apache-2.0), embedded; a character outside the Basic Multilingual Plane
  gets a code of its own and a ToUnicode entry. Plain and PDF/A-2b, every
  compression mode; a page without words, and a file without any, is byte for
  byte what it was. Checked with veraPDF 1.30.4 (PDF/A-2b), and read back
  with pypdf, Poppler, xpdf and Ghostscript.
- Feature `ocr-windows` and the example `windows_ocr_probe`: a trial of
  Windows' built-in text recognition (`Windows.Media.Ocr`). The feature only
  turns on the bindings the example calls; the library has no OCR.

## 0.2.0 (2026-12-22)

New modules, and breaking changes to 0.1.0: `ScannerBackend` gained
`acquire_cancellable`, `ScanError` gained `Cancelled`, and what `image_ops`
measures as print changed. The API is still moving.

- `capture`: `prepare` turns an acquisition's frames into pages worth keeping
  (backing, trim, skew and orientation offers, blank-side measure, whitening
  decision, thumbnails).
  - A card that went through crooked is straightened from its edges
    (`image_ops::estimate_edge_skew`) and trimmed again.
  - A two-sided card whose barcode was read is delivered face first,
    whichever way up it was fed.
  - A document trimmed against a toned backing has the backing left inside
    its box painted white (`image_ops::clear_backing_residue`).
  - `ink_fraction` leaves out backing along a page's edges: on two measured
    blank sides that residue alone read 1.5% and 3.1% against the 2%
    threshold.
- `license` (optional feature): PDF417 and AAMVA. A card's sides are stored
  upright from the barcode read, its picture is taken from the face, and the
  barcode is tried at each quarter turn.
- `profile`: `ScanProfile`, seeded and reconciled against a device.
- `worker`: `ScanWorker<T>`, a polled background job with a deadline, a
  waker, and the application's own job types.
- `image_ops`: whitening, thumbnails and scaling, bake with a JPEG fallback,
  `inspect_rgba`.
- WIA: `acquire_cancellable` stops a transfer between callbacks. Honoured by
  an Ambir nScan 690gt; an Epson ES-400 scanned on, and once needed a power
  cycle afterwards. Every driver error now carries its code.

## 0.1.0 (2026-12-22)

First release. One crate from what were three: a WIA client, a TWAIN client
and a `scanimage` backend, behind the `ScannerBackend` trait.

`image_ops`: crop to the document, quarter-turn and any-angle rotation, skew
and orientation estimates, and sheet detection on white, black and gray
scanner backings.

`ScanError::Offline` for a scanner that is known but not answering.
`ScanError::DeliveredResolution` carries the application's own advice.
`ScannedPage` and the backends' page types print a byte count under `{:?}`,
never the page.
