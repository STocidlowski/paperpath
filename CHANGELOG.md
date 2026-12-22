# Changelog

## 0.1.0 (unreleased)

First release. One crate from what were three: a WIA client, a TWAIN client
and a `scanimage` backend, behind the `ScannerBackend` trait.

`image_ops`: crop to the document, quarter-turn and any-angle rotation, skew
and orientation estimates, and sheet detection on white, black and gray
scanner backings.
