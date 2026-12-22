# Changelog

## Unreleased

New modules; nothing in 0.1.0 was removed. The API is still moving.

- `capture`: `prepare` turns an acquisition's frames into pages worth keeping
  (backing, trim, skew and orientation offers, blank-side measure, whitening
  decision, thumbnails).
- `license` (optional feature): PDF417 and AAMVA; a card's sides are stored
  upright from the barcode read and its picture is taken from the face.
- `profile`: `ScanProfile`, seeded and reconciled against a device.
- `worker`: `ScanWorker`, a polled background job with a deadline.
- `image_ops`: whitening, thumbnails and scaling, bake with a JPEG fallback,
  `inspect_rgba`.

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
