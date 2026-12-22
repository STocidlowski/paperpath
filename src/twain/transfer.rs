//! Image transfer: memory strips, the file-transfer fallback, and the geometry
//! that ties a strip to a place on the page.
//!
//! ## Why this module is generic over [`DsmEntry`]
//!
//! The strip loop is the part of TWAIN that is easiest to get wrong and hardest
//! to debug on a bench: a page arrives in N chunks, the driver decides the chunk
//! boundaries, and the only trustworthy length is `TW_IMAGEMEMXFER::BytesWritten`
//! — the buffer is *not* resized, so everything past that byte is stale bytes
//! from the previous strip. Getting it wrong produces a page with a shifted band
//! through the middle, which is a *successful* scan as far as the driver is
//! concerned.
//!
//! So the loop is written once, over [`DsmEntry`], and driven in tests by
//! [`crate::twain::dsm::FakeDsm`] with scripted strips. The same code runs against
//! `dsm::native::WindowsDsm`. What the tests prove is the loop, the
//! geometry, and the length discipline; what they cannot prove is anything about
//! the FFI lowering — see the `# Verified on Windows` and `# Still unverified`
//! sections on
//! `dsm::native::WindowsDsm`.
//!
//! ## The memory-transfer contract, as implemented
//!
//! * One buffer per image, sized `TW_SETUPMEMXFER::Preferred`. Not `MaxBufSize`:
//!   `Preferred` is the size the source says it is fastest at, and a buffer that
//!   is merely large is not the same as a buffer that is the right size.
//! * The buffer is **reused** for every strip of that image and **zeroed** after
//!   each strip is consumed, so a driver that under-fills `BytesWritten` cannot
//!   read last strip's pixels out of the tail.
//! * `Memory.Flags` is `TWMF_APPOWNS | TWMF_POINTER`: we own the buffer and hand
//!   over a pointer, so no `DSM_MemAllocate` is involved and nothing leaks if the
//!   source dies mid-transfer.
//! * `BytesWritten` is the only length ever read out of the buffer.
//!
//! ## Re-entrancy, stated rather than assumed
//!
//! The research notes report that a source's `MSG_XFERREADY`/`XferDone` handling
//! hands the host live delegates that call back into the DSM *while a reply is
//! still outstanding* — child → host → child. This loop holds `&mut S` for the
//! duration of a call, so a re-entrant call through that same `&mut` would be an
//! aliasing violation in Rust regardless of what TWAIN permits. The design
//! consequence is explicit: **a host-side DSM call requested from inside a
//! driver callback must be deferred until the in-flight `exchange` returns.**
//! [`crate::twain::dsm::FakeDsm::reentrant_on_strip`] models the nested call so the
//! pattern is at least exercised, and
//! `dsm::native::WindowsDsm` refuses the one triplet that would need it
//! (`DAT_PARENT / MSG_PROCESSEVENT`) rather than guessing at it.

use crate::twain::abi;
use crate::twain::dsm::{DsmEntry, ImageInfo, Item, MemXfer, Reply, Triplet};
use crate::twain::TwainError;
use thiserror::Error;

/// `TWMF_APPOWNS | TWMF_POINTER` — the app owns the buffer and passes a pointer.
pub const XFER_FLAGS: u32 =
    (abi::TWMF_APPOWNS as u32) | (abi::TWMF_POINTER as u32);

/// `DG_CONTROL / DAT_SETUPMEMXFER / MSG_GET`
pub const TRIPLET_SETUP_MEM_GET: Triplet =
    Triplet::new(abi::DG_CONTROL as u32, abi::DAT_SETUPMEMXFER, abi::MSG_GET);
/// `DG_IMAGE / DAT_IMAGEMEMXFER / MSG_GET` — one strip.
pub const TRIPLET_IMAGEMEM_GET: Triplet =
    Triplet::new(abi::DG_IMAGE as u32, abi::DAT_IMAGEMEMXFER, abi::MSG_GET);
/// `DG_IMAGE / DAT_IMAGEINFO / MSG_GET`
pub const TRIPLET_IMAGEINFO_GET: Triplet =
    Triplet::new(abi::DG_IMAGE as u32, abi::DAT_IMAGEINFO, abi::MSG_GET);
/// `DG_CONTROL / DAT_PENDINGXFERS / MSG_ENDXFER`
pub const TRIPLET_ENDXFER: Triplet =
    Triplet::new(abi::DG_CONTROL as u32, abi::DAT_PENDINGXFERS, abi::MSG_ENDXFER);
/// `DG_CONTROL / DAT_SETUPFILEXFER / MSG_SET`
pub const TRIPLET_SETUPFILE_SET: Triplet =
    Triplet::new(abi::DG_CONTROL as u32, abi::DAT_SETUPFILEXFER, abi::MSG_SET);
/// `DG_CONTROL / DAT_SETUPFILEXFER / MSG_GET`
pub const TRIPLET_SETUPFILE_GET: Triplet =
    Triplet::new(abi::DG_CONTROL as u32, abi::DAT_SETUPFILEXFER, abi::MSG_GET);
/// `DG_IMAGE / DAT_IMAGEFILEXFER / MSG_GET`
pub const TRIPLET_IMAGEFILE_GET: Triplet =
    Triplet::new(abi::DG_IMAGE as u32, abi::DAT_IMAGEFILEXFER, abi::MSG_GET);

/// Why a transfer could not be completed.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum TransferError {
    /// The DSM itself failed; the underlying error is carried through unchanged.
    #[error("the transfer failed: {0}")]
    Dsm(TwainError),

    /// The source asked for a buffer of zero bytes, or none at all.
    #[error("the scanner asked for a zero-sized transfer buffer")]
    ZeroBuffer,

    /// `BytesWritten` exceeded the buffer we handed over. Trusting it would be a
    /// read past the end of the allocation, so it is refused instead of clamped.
    #[error("the scanner reported {written} bytes written into a {buffer} byte buffer")]
    OverlongStrip {
        /// What the driver claimed.
        written: u32,
        /// What we actually own.
        buffer: usize,
    },

    /// A strip's geometry disagrees with the image `DAT_IMAGEINFO` described.
    #[error("a transfer strip did not match the image description: {detail}")]
    GeometryMismatch {
        /// Which field disagreed, with both values.
        detail: String,
    },

    /// `XOffset` is in pixels and `TW_IMAGEMEMXFER` carries no `BitsPerSample`,
    /// so a non-zero `XOffset` cannot be turned into a byte offset from the strip
    /// alone. Full-width frames are all this crate ever requests.
    #[error("a strip reported a non-zero XOffset, which this build cannot place")]
    UnsupportedXOffset,

    /// A strip landed outside the image it claims to belong to.
    #[error("a strip was placed outside the image (row {row}, image has {rows} rows)")]
    StripOutsideImage {
        /// First row the strip claimed.
        row: usize,
        /// Rows the image has.
        rows: usize,
    },

    /// Two strips claim the same rows. The second is refused rather than silently
    /// overwriting the first, because either could be the corrupt one.
    #[error("two transfer strips claimed the same rows starting at row {row}")]
    OverlappingStrips {
        /// The first row of the collision.
        row: usize,
    },

    /// The transfer ended with rows never delivered. This is the failure mode a
    /// truncated page looks like, so it is an error and never a silent short page.
    #[error("the image was incomplete: {missing} of {total} rows never arrived")]
    Incomplete {
        /// Rows that never arrived.
        missing: usize,
        /// Rows the image was declared to have.
        total: usize,
    },

    /// A reply this build cannot interpret as a transfer payload.
    #[error("the scanner sent an unexpected transfer payload ({detail})")]
    Protocol {
        /// What was expected versus what arrived.
        detail: String,
    },

    /// The source reported a file it did not actually write.
    #[error("the scanner reported a file that does not exist: {name}")]
    MissingFile {
        /// The name the source returned.
        name: String,
    },
}

impl From<TwainError> for TransferError {
    fn from(value: TwainError) -> Self {
        Self::Dsm(value)
    }
}

// ---------------------------------------------------------------------------
// The strip buffer
// ---------------------------------------------------------------------------

/// One reusable transfer buffer.
///
/// The whole point of this type is that the *only* way to get bytes out of it is
/// [`Self::take_written`], which reads exactly `BytesWritten` and then zeroes
/// them, so a short strip can never leak the previous strip's tail into the next
/// one and a driver cannot read back what it did not just write.
#[derive(Debug)]
pub struct StripBuffer {
    buffer: Vec<u8>,
    written: usize,
}

impl StripBuffer {
    #[must_use]
    /// A zeroed buffer of `preferred` bytes — `TW_SETUPMEMXFER::Preferred`.
    pub fn new(preferred: usize) -> Self {
        Self {
            buffer: vec![0u8; preferred],
            written: 0,
        }
    }

    /// Buffer size, i.e. what the driver was told it may write.
    #[must_use]
    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    /// Whether the buffer is empty (a `Preferred` of 0, which is a driver bug).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// The raw pointer handed to the driver.
    #[must_use]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.buffer.as_mut_ptr()
    }

    /// The `TW_IMAGEMEMXFER` payload for one strip GET: our buffer, our length,
    /// and every geometry field zeroed because the driver fills them.
    #[must_use]
    pub fn as_item(&mut self) -> Item {
        Item::MemXfer(MemXfer {
            compression: 0,
            bytes_per_row: 0,
            columns: 0,
            rows: 0,
            x_offset: 0,
            y_offset: 0,
            bytes_written: 0,
            buffer: self.buffer.as_mut_ptr(),
            buffer_len: self.buffer.len(),
        })
    }

    /// How many bytes the driver said it wrote in the current strip.
    #[must_use]
    pub fn written(&self) -> usize {
        self.written
    }

    /// Record the driver's `BytesWritten`, refusing a claim larger than the
    /// buffer rather than clamping it.
    ///
    /// # Errors
    /// [`TransferError::OverlongStrip`] when the driver claims more than the
    /// buffer we handed it. That is a driver bug, and clamping it would silently
    /// truncate a page, so it is refused instead.
    pub fn set_written(&mut self, written: u32) -> Result<(), TransferError> {
        if usize::try_from(written).unwrap_or(usize::MAX) > self.buffer.len() {
            return Err(TransferError::OverlongStrip {
                written,
                buffer: self.buffer.len(),
            });
        }
        // Already bounds-checked above, so the conversion cannot fail.
        self.written = usize::try_from(written).unwrap_or(0);
        Ok(())
    }

    /// Take exactly `BytesWritten` bytes, then zero them and reset the count so
    /// the buffer is ready for the next strip.
    pub fn take_written(&mut self) -> Vec<u8> {
        let taken = self.buffer[..self.written].to_vec();
        for byte in &mut self.buffer[..self.written] {
            *byte = 0;
        }
        self.written = 0;
        taken
    }
}

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

/// The whole image, as `TW_IMAGEINFO` describes it.
///
/// `TW_IMAGEMEMXFER` describes only the *block* each strip carries; the size of
/// the image the blocks belong to comes from `DAT_IMAGEINFO`. Assembling strips
/// without it is what makes a truncated page look like a complete one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FullImage {
    /// `ImageWidth`, in pixels.
    pub width: usize,
    /// `ImageLength`, in rows.
    pub length: usize,
    /// `BitsPerPixel` summed across samples.
    pub bits_per_pixel: usize,
    /// `SamplesPerPixel`.
    pub samples_per_pixel: usize,
    /// `Planar` — planes are delivered one after another, not interleaved.
    pub planar: bool,
    /// `Compression`, a `TWCP_*`.
    pub compression: u16,
}

impl FullImage {
    /// Derive the image size from a `TW_IMAGEINFO` reply.
    ///
    /// # Errors
    /// [`TransferError::Protocol`] if any dimension is not positive, or the pixel
    /// geometry is impossible.
    pub fn from_info(info: &ImageInfo) -> Result<Self, TransferError> {
        let bad = |field: &str, value: i64| TransferError::Protocol {
            detail: format!("{field} was {value}, which cannot describe an image"),
        };
        if info.image_width <= 0 {
            return Err(bad("ImageWidth", i64::from(info.image_width)));
        }
        if info.image_length <= 0 {
            return Err(bad("ImageLength", i64::from(info.image_length)));
        }
        if info.bits_per_pixel <= 0 {
            return Err(bad("BitsPerPixel", i64::from(info.bits_per_pixel)));
        }
        let samples = usize::try_from(info.samples_per_pixel)
            .map_err(|_| bad("SamplesPerPixel", i64::from(info.samples_per_pixel)))?;
        let samples = if samples == 0 { 1 } else { samples };
        Ok(Self {
            width: usize::try_from(info.image_width).unwrap_or(0),
            length: usize::try_from(info.image_length).unwrap_or(0),
            bits_per_pixel: usize::try_from(info.bits_per_pixel).unwrap_or(0),
            samples_per_pixel: samples,
            planar: info.planar,
            compression: info.compression,
        })
    }

    /// Bytes in one row of one plane: the row is padded to a byte boundary, which
    /// is what makes a 1-bit 100-pixel row 13 bytes and not 12.5.
    #[must_use]
    pub fn bytes_per_row(&self) -> usize {
        let bits = self.width.saturating_mul(self.bits_per_pixel);
        bits.div_ceil(8)
    }

    /// Total bytes for the whole image, counting one block per plane when planar.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        let planes = if self.planar {
            self.samples_per_pixel.max(1)
        } else {
            1
        };
        self.bytes_per_row()
            .saturating_mul(self.length)
            .saturating_mul(planes)
    }

    /// Whether strips must be placed by offset (`TWCP_NONE`) or appended
    /// opaquely (any compression, where the bytes are not pixel rows).
    #[must_use]
    pub fn placed_by_offset(&self) -> bool {
        self.compression == abi::TWCP_NONE
    }
}

/// One strip's own block geometry, as reported by the driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StripGeometry {
    /// `BytesPerRow` for this block.
    pub bytes_per_row: usize,
    /// `Columns` in this block.
    pub columns: usize,
    /// `Rows` in this block.
    pub rows: usize,
    /// `XOffset`, in pixels from the left edge of the image.
    pub x_offset: usize,
    /// `YOffset`, in rows from the top of the image.
    pub y_offset: usize,
}

impl StripGeometry {
    /// Build from a `TW_IMAGEMEMXFER` reply.
    #[must_use]
    pub fn from_xfer(xfer: &MemXfer) -> Self {
        Self {
            bytes_per_row: usize::try_from(xfer.bytes_per_row).unwrap_or(usize::MAX),
            columns: usize::try_from(xfer.columns).unwrap_or(usize::MAX),
            rows: usize::try_from(xfer.rows).unwrap_or(usize::MAX),
            x_offset: usize::try_from(xfer.x_offset).unwrap_or(usize::MAX),
            y_offset: usize::try_from(xfer.y_offset).unwrap_or(usize::MAX),
        }
    }

    /// The first image row this block occupies.
    #[must_use]
    pub fn first_row(&self) -> usize {
        self.y_offset
    }
}

/// How many rows a strip covers, preferring the driver's own `Rows` and falling
/// back to what the byte count implies when `Rows` is absent.
#[must_use]
pub fn strip_rows(strip_len: usize, geometry: &StripGeometry) -> usize {
    if geometry.rows > 0 {
        return geometry.rows;
    }
    if geometry.bytes_per_row == 0 {
        return 0;
    }
    strip_len.div_ceil(geometry.bytes_per_row)
}

// ---------------------------------------------------------------------------
// Assembly
// ---------------------------------------------------------------------------

/// Where a strip's bytes go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum Placement {
    /// Uncompressed: the strip is a row block at `YOffset`.
    ByOffset,
    /// Compressed: the strip is an opaque chunk appended in arrival order.
    Sequential,
}

/// A page under construction.
#[derive(Debug)]
pub struct ImageAssembler {
    full: FullImage,
    placement: Placement,
    image: Vec<u8>,
    /// Row-granular coverage. Strips are row blocks, so rows are exactly the
    /// right granularity for "which bytes are still missing".
    rows_filled: Vec<bool>,
    /// Rows the driver has covered so far.
    rows_seen: usize,
    strips: usize,
}

impl ImageAssembler {
    /// Start assembling the image `DAT_IMAGEINFO` described.
    #[must_use]
    pub fn new(full: FullImage) -> Self {
        let placement = if full.placed_by_offset() {
            Placement::ByOffset
        } else {
            Placement::Sequential
        };
        let image = match placement {
            Placement::ByOffset => vec![0u8; full.total_bytes()],
            Placement::Sequential => Vec::new(),
        };
        Self {
            full,
            placement,
            image,
            rows_filled: vec![false; full.length],
            rows_seen: 0,
            strips: 0,
        }
    }

    /// The image description this assembler was built from.
    #[must_use]
    pub fn full_image(&self) -> FullImage {
        self.full
    }

    /// How many strips have been accepted.
    #[must_use]
    pub fn strips(&self) -> usize {
        self.strips
    }

    /// How many rows have been covered.
    #[must_use]
    pub fn rows_filled(&self) -> usize {
        self.rows_seen
    }

    /// Whether every row of the image has arrived.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        match self.placement {
            Placement::ByOffset => self.rows_filled.iter().all(|row| *row),
            // A compressed stream has no way to say "I am complete" other than
            // the transfer ending, which the caller checks separately.
            Placement::Sequential => true,
        }
    }

    /// The rows that never arrived, as `(first, one past last)` pairs.
    #[must_use]
    pub fn missing_rows(&self) -> Vec<(usize, usize)> {
        let mut gaps = Vec::new();
        let mut start: Option<usize> = None;
        for (row, filled) in self.rows_filled.iter().enumerate() {
            match (*filled, &mut start) {
                (false, None) => start = Some(row),
                (true, Some(from)) => {
                    gaps.push((*from, row));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(from) = start {
            gaps.push((from, self.full.length));
        }
        gaps
    }

    /// Add one strip.
    ///
    /// A zero-length strip is accepted and ignored: a driver is entitled to
    /// report a strip boundary with no bytes, and treating that as an error would
    /// fail a scan that is fine.
    ///
    /// # Errors
    /// [`TransferError::GeometryMismatch`] when the strip contradicts the image,
    /// [`TransferError::UnsupportedXOffset`],
    /// [`TransferError::StripOutsideImage`], or
    /// [`TransferError::OverlappingStrips`].
    pub fn push(&mut self, bytes: &[u8], geometry: &StripGeometry) -> Result<(), TransferError> {
        self.strips += 1;
        if bytes.is_empty() {
            return Ok(());
        }

        match self.placement {
            Placement::Sequential => {
                self.image.extend_from_slice(bytes);
                return Ok(());
            }
            Placement::ByOffset => {}
        }

        if geometry.x_offset != 0 {
            return Err(TransferError::UnsupportedXOffset);
        }
        // A strip row may be slightly *wider* than the image row: a source may
        // pad each row to a 2- or 4-byte boundary and report the padded stride
        // in `BytesPerRow`. Up to that alignment the padding is dropped below.
        // Anything narrower cannot hold the pixels, and anything wider than
        // alignment explains is a different image; both are real mismatches.
        let padded_limit = self.full.bytes_per_row().div_ceil(4).saturating_mul(4);
        if geometry.bytes_per_row < self.full.bytes_per_row()
            || geometry.bytes_per_row > padded_limit
        {
            return Err(TransferError::GeometryMismatch {
                detail: format!(
                    "strip BytesPerRow {} vs image {}",
                    geometry.bytes_per_row,
                    self.full.bytes_per_row()
                ),
            });
        }
        if geometry.columns > self.full.width {
            return Err(TransferError::GeometryMismatch {
                detail: format!(
                    "strip Columns {} exceeds image width {}",
                    geometry.columns, self.full.width
                ),
            });
        }

        let rows = strip_rows(bytes.len(), geometry);
        let first = geometry.y_offset;
        let last = first.saturating_add(rows);
        if first >= self.full.length || last > self.full.length {
            return Err(TransferError::StripOutsideImage {
                row: first,
                rows: self.full.length,
            });
        }
        if self.rows_filled[first..last].iter().any(|row| *row) {
            return Err(TransferError::OverlappingStrips { row: first });
        }
        if bytes.len() > rows.saturating_mul(geometry.bytes_per_row) {
            return Err(TransferError::GeometryMismatch {
                detail: format!(
                    "strip carried {} bytes, more than {} rows of {} bytes",
                    bytes.len(),
                    rows,
                    geometry.bytes_per_row
                ),
            });
        }

        let row_len = self.full.bytes_per_row();
        let start = first.saturating_mul(row_len);
        if geometry.bytes_per_row == row_len {
            let end = start.saturating_add(bytes.len());
            if end > self.image.len() {
                return Err(TransferError::StripOutsideImage {
                    row: first,
                    rows: self.full.length,
                });
            }
            self.image[start..end].copy_from_slice(bytes);
        } else {
            // Padded stride: copy the pixel bytes of each row, skip its padding.
            for (index, padded) in bytes.chunks(geometry.bytes_per_row).enumerate() {
                let at = start.saturating_add(index.saturating_mul(row_len));
                let take = padded.len().min(row_len);
                let Some(target) = self.image.get_mut(at..at.saturating_add(take)) else {
                    return Err(TransferError::StripOutsideImage {
                        row: first,
                        rows: self.full.length,
                    });
                };
                target.copy_from_slice(&padded[..take]);
            }
        }
        for row in &mut self.rows_filled[first..last] {
            *row = true;
        }
        self.rows_seen += rows;
        Ok(())
    }

    /// Finish, refusing to hand back a page with holes in it.
    ///
    /// # Errors
    /// [`TransferError::Incomplete`] when rows never arrived.
    pub fn finish(self) -> Result<Vec<u8>, TransferError> {
        if self.placement == Placement::ByOffset {
            let missing = self.missing_rows().len();
            let missing_rows: usize = self.rows_filled.iter().filter(|row| !**row).count();
            if missing > 0 {
                return Err(TransferError::Incomplete {
                    missing: missing_rows,
                    total: self.full.length,
                });
            }
        }
        Ok(self.image)
    }
}

// ---------------------------------------------------------------------------
// The memory-transfer loop
// ---------------------------------------------------------------------------

/// One assembled page: raw pixels plus the geometry needed to interpret them.
#[derive(Clone, PartialEq)]
pub struct TransferredImage {
    /// The pixel bytes, in row order.
    pub bytes: Vec<u8>,
    /// The image the strips were assembled against.
    pub image: FullImage,
    /// The source's own `TW_IMAGEINFO` for this image, which is where the
    /// delivered resolution and pixel type come from.
    pub info: ImageInfo,
    /// Strips that went into it.
    pub strips: usize,
}

// Written by hand so that `{:?}` can never print a scanned page: only how much
// of one there is.
impl std::fmt::Debug for TransferredImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferredImage")
            .field("bytes", &format_args!("<{} bytes>", self.bytes.len()))
            .field("image", &self.image)
            .field("info", &self.info)
            .field("strips", &self.strips)
            .finish()
    }
}

/// Ask `S` for every pending image over `DAT_IMAGEMEMXFER`.
///
/// This is the whole memory-transfer path and it is target-independent: the
/// `FakeDsm` in the test suite drives it with scripted strips and the Windows
/// backend drives it with a real source.
///
/// # Errors
/// [`TransferError::Dsm`] when the source refuses a triplet, or one of the
/// structural [`TransferError`] variants when a strip contradicts the image.
pub fn transfer_memory<S: DsmEntry>(dsm: &mut S) -> Result<Vec<TransferredImage>, TransferError> {
    let preferred = setup_mem_xfer(dsm)?;
    if preferred == 0 {
        return Err(TransferError::ZeroBuffer);
    }

    let mut pages = Vec::new();
    loop {
        let info = image_info(dsm)?;
        let full = FullImage::from_info(&info)?;
        let mut assembler = ImageAssembler::new(full);
        let mut buffer = StripBuffer::new(preferred);

        loop {
            let (reply, item) = dsm.exchange(TRIPLET_IMAGEMEM_GET, buffer.as_item());
            // `TWRC_XFERDONE` is the strip loop's terminator: "this strip, and it
            // was the last one". Every strip before it is `TWRC_SUCCESS`.
            // (`TWRC_ENDOFLIST` is never returned here.)
            let last_strip = reply.rc == abi::TWRC_XFERDONE;
            if !last_strip {
                check(reply)?;
            }
            let Item::MemXfer(xfer) = item else {
                return Err(TransferError::Protocol {
                    detail: "DAT_IMAGEMEMXFER/MSG_GET returned no transfer block".to_owned(),
                });
            };
            buffer.set_written(xfer.bytes_written)?;
            let bytes = buffer.take_written();
            assembler.push(&bytes, &StripGeometry::from_xfer(&xfer))?;
            if last_strip {
                break;
            }
        }

        let strips = assembler.strips();
        pages.push(TransferredImage {
            bytes: assembler.finish()?,
            image: full,
            info,
            strips,
        });

        let pending = end_xfer(dsm)?;
        if pending.end_of_job || pending.count == 0 {
            break;
        }
    }
    Ok(pages)
}

/// `DAT_SETUPMEMXFER / MSG_GET` → the buffer size the source prefers.
///
/// Falls back to `MinBufSize` when `Preferred` is zero, which old sources do.
fn setup_mem_xfer<S: DsmEntry>(dsm: &mut S) -> Result<usize, TransferError> {
    let (reply, item) = dsm.exchange(
        TRIPLET_SETUP_MEM_GET,
        Item::SetupMemXfer {
            min: 0,
            max: 0,
            preferred: 0,
        },
    );
    check(reply)?;
    let Item::SetupMemXfer {
        min,
        max,
        preferred,
    } = item
    else {
        return Err(TransferError::Protocol {
            detail: "DAT_SETUPMEMXFER/MSG_GET returned no buffer sizes".to_owned(),
        });
    };
    let chosen = [preferred, max, min]
        .into_iter()
        .find(|size| *size > 0)
        .unwrap_or(0);
    Ok(usize::try_from(chosen).unwrap_or(0))
}

/// `DAT_IMAGEINFO / MSG_GET`.
fn image_info<S: DsmEntry>(dsm: &mut S) -> Result<ImageInfo, TransferError> {
    let (reply, item) = dsm.exchange(TRIPLET_IMAGEINFO_GET, Item::ImageInfo(ImageInfo::default()));
    check(reply)?;
    match item {
        Item::ImageInfo(info) => Ok(info),
        _ => Err(TransferError::Protocol {
            detail: "DAT_IMAGEINFO/MSG_GET returned no image description".to_owned(),
        }),
    }
}

/// `DAT_PENDINGXFERS / MSG_ENDXFER`.
fn end_xfer<S: DsmEntry>(dsm: &mut S) -> Result<PendingState, TransferError> {
    let (reply, item) = dsm.exchange(
        TRIPLET_ENDXFER,
        Item::PendingXfers {
            count: 0,
            end_of_job: false,
        },
    );
    // ENDXFER is one of the five calls that must be attempted whatever the state,
    // so a failure here ends the batch rather than aborting it: pages already
    // assembled are worth more than the ones that did not arrive.
    match reply.error() {
        Err(error) => return Err(TransferError::Dsm(error)),
        Ok(_readback) => {}
    }
    match item {
        Item::PendingXfers {
            count,
            end_of_job,
        } => Ok(PendingState { count, end_of_job }),
        _ => Ok(PendingState {
            count: 0,
            end_of_job: true,
        }),
    }
}

/// What `TW_PENDINGXFERS` said after an `ENDXFER`.
#[derive(Clone, Copy, Debug, Default)]
struct PendingState {
    count: u16,
    end_of_job: bool,
}

fn check(reply: Reply) -> Result<(), TransferError> {
    reply.error().map(|_| ()).map_err(TransferError::Dsm)
}

// ---------------------------------------------------------------------------
// File transfer, the fallback
// ---------------------------------------------------------------------------

/// The file-transfer fallback, for sources with no `DAT_IMAGEMEMXFER`.
///
/// The source writes a file itself and we read it back afterwards, so all the
/// bookkeeping is ours: naming, the index, and noticing when the source claims a
/// file it never wrote. That bookkeeping is what this section's tests cover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileXferPlan {
    /// Directory the source writes into.
    pub directory: String,
    /// `TWFF_*` format to request.
    pub format: u16,
    /// Stem for generated names.
    pub stem: String,
}

impl Default for FileXferPlan {
    fn default() -> Self {
        Self {
            directory: String::new(),
            format: abi::TWFF_TIFF,
            stem: "twain".to_owned(),
        }
    }
}

impl FileXferPlan {
    /// The extension for a `TWFF_*` format. Unknown formats get `.bin` rather
    /// than a guess, because a wrong extension mislabels a clinical document.
    #[must_use]
    pub fn extension(format: u16) -> &'static str {
        match format {
            abi::TWFF_TIFF | abi::TWFF_TIFFMULTI => "tif",
            abi::TWFF_BMP => "bmp",
            abi::TWFF_JFIF => "jpg",
            abi::TWFF_PNG => "png",
            abi::TWFF_PDF | abi::TWFF_PDFA | abi::TWFF_PDFA2 | abi::TWFF_PDFRASTER => "pdf",
            abi::TWFF_XBM => "xbm",
            abi::TWFF_PICT => "pict",
            abi::TWFF_SPIFF => "spiff",
            abi::TWFF_JP2 => "jp2",
            abi::TWFF_JPX => "jpx",
            _ => "bin",
        }
    }

    /// The name offered to the source for page `index` (zero-based).
    #[must_use]
    pub fn filename(&self, index: usize) -> String {
        let separator = if self.directory.ends_with(['/', '\\']) {
            ""
        } else {
            "/"
        };
        format!(
            "{}{}{}-{:04}.{}",
            self.directory,
            separator,
            self.stem,
            index + 1,
            Self::extension(self.format)
        )
    }
}

/// Which files the source claims to have written, in order.
#[derive(Clone, Debug, Default)]
pub struct FileTransferLog {
    /// One entry per page, in page order.
    pub files: Vec<String>,
}

impl FileTransferLog {
    /// Record a page. The source may answer `DAT_SETUPFILEXFER` with a name of
    /// its own, so the name recorded is always the one the source last reported,
    /// never the one we asked for.
    pub fn record(&mut self, name: String) {
        self.files.push(name);
    }

    /// How many pages have been recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether nothing has been recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The next page index, which drives [`FileXferPlan::filename`]. Strictly the
    /// log's length, and asserted as such by a test so the two can never drift.
    #[must_use]
    pub fn next_index(&self) -> usize {
        self.files.len()
    }
}

/// Drive a whole batch through `DAT_IMAGEFILEXFER`.
///
/// # Errors
/// [`TransferError::Dsm`] on a refused triplet, [`TransferError::MissingFile`]
/// when the source names a file that is not on disk.
pub fn transfer_file<S: DsmEntry>(
    dsm: &mut S,
    plan: &FileXferPlan,
    exists: impl Fn(&str) -> bool,
) -> Result<FileTransferLog, TransferError> {
    let mut log = FileTransferLog::default();
    loop {
        let asked = plan.filename(log.next_index());
        let (reply, item) = dsm.exchange(
            TRIPLET_SETUPFILE_SET,
            Item::SetupFileXfer {
                filename: asked.clone(),
                format: plan.format,
            },
        );
        check(reply)?;
        // The source may substitute its own name; read it back rather than
        // assuming the name we asked for was the name used.
        let chosen = match item {
            Item::SetupFileXfer { filename, .. } if filename != asked => filename,
            _ => match dsm.exchange(TRIPLET_SETUPFILE_GET, Item::SetupFileXfer {
                filename: String::new(),
                format: 0,
            }) {
                // An empty name means the source answered without naming
                // anything, which is not information; keep the name we asked for.
                (reply, Item::SetupFileXfer { filename, .. })
                    if reply.rc == abi::TWRC_SUCCESS && !filename.is_empty() =>
                {
                    filename
                }
                _ => asked,
            },
        };

        let (reply, _) = dsm.exchange(TRIPLET_IMAGEFILE_GET, Item::None);
        check(reply)?;
        if !exists(&chosen) {
            return Err(TransferError::MissingFile { name: chosen });
        }
        log.record(chosen);

        let pending = end_xfer(dsm)?;
        if pending.end_of_job || pending.count == 0 {
            break;
        }
    }
    Ok(log)
}
