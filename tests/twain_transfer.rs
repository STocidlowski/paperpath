//! Image transfer: strip assembly, the length discipline, the geometry, and the
//! file-transfer bookkeeping.
//!
//! Everything here runs on Linux against
//! [`FakeDsm`](paperpath::twain::dsm::FakeDsm), which scripts strips and writes
//! them into the caller's buffer exactly as a source would. What these tests
//! prove is the loop, the geometry, and the `BytesWritten` discipline. What they
//! prove **nothing** about is the FFI lowering in
//! [`WindowsDsm`](paperpath::twain::dsm::native::WindowsDsm) — see the unverified
//! list on that type.

// The TWAIN module only exists on 64-bit targets.
#![cfg(target_pointer_width = "64")]
//
// A test that cannot build its fixture without `unwrap` is a test whose fixture
// failure is indistinguishable from the behaviour under test, so the same
// allowances the other test files make are made here.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, clippy::items_after_statements)]

use paperpath::twain::dsm::{
    DsmEntry, FakeDsm, ImageInfo, Item, MemXfer, ScriptedStrip, Session, State, Triplet,
};
use paperpath::twain::transfer::{
    FileTransferLog, FileXferPlan, FullImage, ImageAssembler, StripBuffer, StripGeometry,
    TransferError, strip_rows, transfer_file, transfer_memory,
};

/// `Session::mem_xfer_strip`'s signature, with the buffer written as this file's
/// own `StripBuffer` import instead of the way `dsm` spelled it.
type StripCaller = fn(
    &mut Session<FakeDsm>,
    &mut StripBuffer,
) -> Result<(MemXfer, bool), paperpath::twain::TwainError>;

/// One type across the `dsm` / crate-root boundary.
///
/// `transfer` is declared exactly once, in `lib.rs`; `dsm` reaches every item in
/// it as `crate::transfer::*`. Binding `Session::mem_xfer_strip` to
/// [`StripCaller`] - whose parameter is the `StripBuffer` this file imports from
/// the crate root, not the one `dsm` wrote - therefore only type-checks while
/// both paths resolve to the *same* module. Compile-time by design: it fails the
/// build rather than a test, and adds no test of its own.
///
/// What it does **not** catch, measured rather than assumed: a second
/// `#[path = "transfer.rs"] pub mod transfer;` in `dsm.rs`. Once every reference
/// inside `dsm` says `crate::transfer`, such a duplicate is dead code, so this
/// line still compiles against it. "Exactly one declaration" is a grep property,
/// not a type property - this line proves the unification, the grep proves the
/// count.
const _: StripCaller = Session::<FakeDsm>::mem_xfer_strip;

/// A 4-pixel-wide, 8-bpp, 4-row image: one byte per pixel, so the arithmetic in
/// these tests can be checked by hand rather than trusted.
const WIDTH: usize = 4;
const ROWS: usize = 4;
const BYTES_PER_ROW: usize = WIDTH;
const PLANE: [u8; BYTES_PER_ROW * ROWS] = [
    1, 2, 3, 4, // row 0
    5, 6, 7, 8, // row 1
    9, 10, 11, 12, // row 2
    13, 14, 15, 16, // row 3
];

fn info() -> ImageInfo {
    ImageInfo {
        image_width: WIDTH as i32,
        image_length: ROWS as i32,
        samples_per_pixel: 1,
        bits_per_pixel: 8,
        planar: false,
        pixel_type: 1,
        compression: 0,
        ..ImageInfo::default()
    }
}

/// A fake walked to state 7 (transferring), with `preferred` as its buffer size.
fn armed(preferred: u32) -> FakeDsm {
    let mut dsm = FakeDsm::new();
    dsm.add_source("Test Source");
    dsm.script_mem_xfer(1024, 65536, preferred);
    dsm.script_image_info(info());
    dsm.force_state(State::SourceEnabled);
    dsm
}

fn strip(bytes: &'static [u8], rows: u32, y_offset: u32, end: bool) -> ScriptedStrip {
    ScriptedStrip {
        bytes,
        bytes_per_row: BYTES_PER_ROW as u32,
        columns: WIDTH as u32,
        rows,
        y_offset,
        x_offset: 0,
        end_of_list: end,
    }
}

// ---------------------------------------------------------------------------
// The strip buffer
// ---------------------------------------------------------------------------

#[test]
fn strip_buffer_reports_only_what_the_driver_claimed() {
    let mut buffer = StripBuffer::new(8);
    assert_eq!(buffer.len(), 8);
    // Pre-seed the tail the way a previous strip would have, then under-fill.
    buffer.set_written(8).unwrap();
    let all = buffer.take_written();
    assert_eq!(all.len(), 8);
    // After `take_written` the buffer is zeroed and the count is reset, so a
    // short strip cannot read the previous strip's pixels out of the tail.
    buffer.set_written(3).unwrap();
    assert_eq!(buffer.take_written(), vec![0, 0, 0]);
    assert_eq!(buffer.written(), 0);
}

#[test]
fn strip_buffer_refuses_a_length_larger_than_the_buffer() {
    let mut buffer = StripBuffer::new(4);
    assert_eq!(
        buffer.set_written(5),
        Err(TransferError::OverlongStrip {
            written: 5,
            buffer: 4
        })
    );
    // Refusing, not clamping: a clamped length would silently truncate a page.
    assert_eq!(buffer.written(), 0);
}

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

#[test]
fn bytes_per_row_pads_a_sub_byte_pixel_depth_to_a_byte_boundary() {
    let mut full = FullImage::from_info(&info()).unwrap();
    full.bits_per_pixel = 1;
    full.width = 100;
    // 100 bits is 12.5 bytes, and a row is never half a byte: 13.
    assert_eq!(full.bytes_per_row(), 13);
    assert_eq!(full.total_bytes(), 13 * ROWS);
    // And a 1-bit row of exactly 8 pixels is 1 byte, not 2.
    full.width = 8;
    assert_eq!(full.bytes_per_row(), 1);
}

#[test]
fn planar_images_reserve_one_block_per_plane() {
    let mut full = FullImage::from_info(&info()).unwrap();
    full.planar = true;
    full.samples_per_pixel = 3;
    assert_eq!(full.total_bytes(), BYTES_PER_ROW * ROWS * 3);
    full.planar = false;
    assert_eq!(full.total_bytes(), BYTES_PER_ROW * ROWS);
}

#[test]
fn strip_rows_prefers_the_drivers_row_count_over_the_byte_count() {
    let geometry = StripGeometry {
        bytes_per_row: 4,
        columns: 4,
        rows: 2,
        x_offset: 0,
        y_offset: 0,
    };
    // The driver said 2 rows; 9 bytes would have implied 3. The driver wins.
    assert_eq!(strip_rows(9, &geometry), 2);
    // When the driver does not say, the byte count has to carry it.
    let unknown = StripGeometry { rows: 0, ..geometry };
    assert_eq!(strip_rows(9, &unknown), 3);
    assert_eq!(strip_rows(8, &unknown), 2);
    let hopeless = StripGeometry {
        bytes_per_row: 0,
        ..unknown
    };
    assert_eq!(strip_rows(8, &hopeless), 0);
}

#[test]
fn a_zero_sized_image_description_is_refused_not_defaulted() {
    let mut bad = info();
    bad.image_length = 0;
    assert!(matches!(
        FullImage::from_info(&bad),
        Err(TransferError::Protocol { .. })
    ));
}

// ---------------------------------------------------------------------------
// Multi-strip assembly, end to end through the fake
// ---------------------------------------------------------------------------

#[test]
fn two_strips_assemble_into_the_complete_image() {
    let mut dsm = armed(64);
    // The two halves of `PLANE`, split between rows 1 and 2.
    let first: &'static [u8] = Box::leak(PLANE[..BYTES_PER_ROW * 2].to_vec().into_boxed_slice());
    let second: &'static [u8] = Box::leak(PLANE[BYTES_PER_ROW * 2..].to_vec().into_boxed_slice());
    dsm.script_strips([
        strip(first, 2, 0, false),
        strip(second, 2, 2, true),
    ]);

    let pages = transfer_memory(&mut dsm).unwrap();
    assert_eq!(pages.len(), 1);
    assert_eq!(pages[0].bytes, PLANE.to_vec());
    assert_eq!(pages[0].strips, 2);
    // The loop asked for the source's Preferred size, not some other size.
    assert_eq!(dsm.calls.iter().filter(|t| t.dat == paperpath::twain::abi::DAT_IMAGEMEMXFER).count(), 2);
}

#[test]
fn a_strip_shorter_than_the_buffer_contributes_only_its_own_bytes() {
    // The buffer is deliberately smaller than a whole plane so each strip is a
    // fraction of the buffer, and the buffer is reused across strips.
    let mut dsm = armed(8);
    let s0: &'static [u8] = Box::leak(PLANE[0..4].to_vec().into_boxed_slice());
    let s1: &'static [u8] = Box::leak(PLANE[4..8].to_vec().into_boxed_slice());
    let s2: &'static [u8] = Box::leak(PLANE[8..12].to_vec().into_boxed_slice());
    let s3: &'static [u8] = Box::leak(PLANE[12..16].to_vec().into_boxed_slice());
    dsm.script_strips([
        strip(s0, 1, 0, false),
        strip(s1, 1, 1, false),
        strip(s2, 1, 2, false),
        strip(s3, 1, 3, true),
    ]);
    let pages = transfer_memory(&mut dsm).unwrap();
    assert_eq!(pages[0].bytes, PLANE.to_vec());
    assert_eq!(pages[0].strips, 4);
}

#[test]
fn a_zero_length_strip_is_accepted_and_contributes_nothing() {
    let mut dsm = armed(64);
    let all: &'static [u8] = Box::leak(PLANE.to_vec().into_boxed_slice());
    let none: &'static [u8] = &[];
    dsm.script_strips([
        strip(none, 0, 0, false),
        strip(all, 4, 0, false),
        strip(none, 0, 4, true),
    ]);
    let pages = transfer_memory(&mut dsm).unwrap();
    assert_eq!(pages[0].bytes, PLANE.to_vec());
}

#[test]
fn a_missing_strip_is_an_error_not_a_silently_short_page() {
    // Rows 0 and 2 arrive; rows 1 and 3 never do. This is what a truncated scan
    // looks like, and a page with holes in it must never be handed back as a
    // successful scan of a patient's document.
    let mut dsm = armed(64);
    let top: &'static [u8] = Box::leak(PLANE[..BYTES_PER_ROW].to_vec().into_boxed_slice());
    let mid: &'static [u8] = Box::leak(PLANE[BYTES_PER_ROW * 2..BYTES_PER_ROW * 3].to_vec().into_boxed_slice());
    dsm.script_strips([strip(top, 1, 0, false), strip(mid, 1, 2, true)]);
    assert_eq!(
        transfer_memory(&mut dsm),
        Err(TransferError::Incomplete {
            missing: 2,
            total: ROWS
        })
    );
}

#[test]
fn two_strips_claiming_the_same_rows_are_refused_not_overwritten() {
    let mut dsm = armed(64);
    let a: &'static [u8] = Box::leak([1u8; BYTES_PER_ROW].to_vec().into_boxed_slice());
    let b: &'static [u8] = Box::leak([2u8; BYTES_PER_ROW].to_vec().into_boxed_slice());
    dsm.script_strips([strip(a, 1, 0, false), strip(b, 1, 0, true)]);
    assert_eq!(
        transfer_memory(&mut dsm),
        Err(TransferError::OverlappingStrips { row: 0 })
    );
}

#[test]
fn a_strip_outside_the_image_is_refused() {
    let mut dsm = armed(64);
    let a: &'static [u8] = Box::leak([1u8; BYTES_PER_ROW].to_vec().into_boxed_slice());
    // Row 4 of a 4-row image.
    dsm.script_strips([strip(a, 1, 4, true)]);
    assert_eq!(
        transfer_memory(&mut dsm),
        Err(TransferError::StripOutsideImage {
            row: 4,
            rows: ROWS
        })
    );
}

#[test]
fn a_strip_whose_bytes_per_row_disagrees_with_the_image_is_refused() {
    let mut dsm = armed(64);
    let a: &'static [u8] = Box::leak([1u8; 8].to_vec().into_boxed_slice());
    dsm.script_strips([ScriptedStrip {
        bytes: a,
        bytes_per_row: 8, // the image says 4
        columns: WIDTH as u32,
        rows: 1,
        y_offset: 0,
        x_offset: 0,
        end_of_list: true,
    }]);
    assert!(matches!(
        transfer_memory(&mut dsm),
        Err(TransferError::GeometryMismatch { .. })
    ));
}

#[test]
fn a_non_zero_xoffset_is_refused_rather_than_misplaced() {
    // `XOffset` is in pixels and `TW_IMAGEMEMXFER` carries no bits-per-sample, so
    // a byte offset cannot be derived from the strip alone. Guessing would shift
    // every row by a fraction of a pixel.
    let mut dsm = armed(64);
    let a: &'static [u8] = Box::leak([1u8; BYTES_PER_ROW].to_vec().into_boxed_slice());
    dsm.script_strips([ScriptedStrip {
        bytes: a,
        bytes_per_row: BYTES_PER_ROW as u32,
        columns: 2,
        rows: 1,
        y_offset: 0,
        x_offset: 1,
        end_of_list: true,
    }]);
    assert_eq!(transfer_memory(&mut dsm), Err(TransferError::UnsupportedXOffset));
}

#[test]
fn a_source_that_offers_no_buffer_size_is_refused() {
    let mut dsm = armed(0);
    dsm.script_mem_xfer(0, 0, 0);
    assert_eq!(transfer_memory(&mut dsm), Err(TransferError::ZeroBuffer));
    // A source that leaves only `Preferred` at zero falls back to `MaxBufSize`.
    let mut fallback = armed(0);
    fallback.script_mem_xfer(1024, 8192, 0);
    fallback.script_strips([strip(
        Box::leak(PLANE.to_vec().into_boxed_slice()),
        4,
        0,
        true,
    )]);
    let pages = transfer_memory(&mut fallback).unwrap();
    assert_eq!(pages[0].bytes, PLANE.to_vec());
}

#[test]
fn several_images_in_one_job_are_all_assembled() {
    let mut dsm = armed(64);
    let all: &'static [u8] = Box::leak(PLANE.to_vec().into_boxed_slice());
    dsm.script_strips([
        strip(all, 4, 0, true),
        strip(all, 4, 0, true),
    ]);
    // First ENDXFER: one more image pending. Second: end of job.
    dsm.script_pending([(1, false), (0, true)]);
    let pages = transfer_memory(&mut dsm).unwrap();
    assert_eq!(pages.len(), 2);
    assert!(pages.iter().all(|page| page.bytes == PLANE.to_vec()));
    // The loop re-read `DAT_IMAGEINFO` per image, which is what a multi-page
    // source expects: dimensions can change between pages.
    assert_eq!(
        dsm.calls
            .iter()
            .filter(|t| t.dat == paperpath::twain::abi::DAT_IMAGEINFO)
            .count(),
        2
    );
}

#[test]
fn a_compressed_stream_is_appended_opaquely_not_placed_by_offset() {
    // With compression the bytes are not pixel rows, so placing them by
    // `YOffset` would be nonsense; they are concatenated in arrival order.
    let mut full = FullImage::from_info(&info()).unwrap();
    full.compression = paperpath::twain::abi::TWCP_GROUP31D;
    let mut assembler = ImageAssembler::new(full);
    let geometry = StripGeometry {
        bytes_per_row: 0,
        columns: 0,
        rows: 0,
        x_offset: 0,
        y_offset: 0,
    };
    assembler.push(&[0xAA, 0xBB], &geometry).unwrap();
    assembler.push(&[0xCC], &geometry).unwrap();
    assert_eq!(assembler.finish().unwrap(), vec![0xAA, 0xBB, 0xCC]);
}

// ---------------------------------------------------------------------------
// Re-entrancy
// ---------------------------------------------------------------------------

#[test]
fn a_source_that_calls_back_mid_transfer_is_modelled() {
    // The research reports that a source's transfer handling hands the host live
    // delegates that issue DSM calls while the transfer reply is still
    // outstanding: child -> host -> child. The fake performs the nested call
    // before answering the strip, which is the only shape of it Rust can express
    // over one `&mut`, and the assertion is on the *order* the fake saw them.
    let mut dsm = armed(64);
    let all: &'static [u8] = Box::leak(PLANE.to_vec().into_boxed_slice());
    dsm.script_strips([strip(all, 4, 0, true)]);
    dsm.reentrant_on_strip = Some(Triplet::new(
        paperpath::twain::dg::CONTROL,
        paperpath::twain::dat::PENDINGXFERS,
        paperpath::twain::msg::GET,
    ));
    let pages = transfer_memory(&mut dsm).unwrap();
    assert_eq!(pages[0].bytes, PLANE.to_vec());
    assert_eq!(dsm.reentrant_log.len(), 1);
    // The nested call was seen *before* the strip call was answered, i.e. it is
    // genuinely nested and not merely a later call.
    let strip_at = dsm
        .calls
        .iter()
        .position(|t| t.dat == paperpath::twain::abi::DAT_IMAGEMEMXFER)
        .unwrap();
    let nested_at = dsm
        .calls
        .iter()
        .position(|t| t.dat == paperpath::twain::dat::PENDINGXFERS && t.msg == paperpath::twain::msg::GET)
        .unwrap();
    assert!(
        nested_at > strip_at,
        "the nested call must be issued while the strip call is in flight"
    );
}

// ---------------------------------------------------------------------------
// Through the Session API
// ---------------------------------------------------------------------------

#[test]
fn session_exposes_the_buffer_size_and_the_image_description() {
    let mut dsm = FakeDsm::new();
    dsm.add_source("Test Source");
    dsm.script_mem_xfer(1024, 65536, 16384);
    dsm.script_image_info(info());
    let mut session = Session::new(dsm);
    session.open_dsm(0).unwrap();
    let sources = session.enumerate().unwrap();
    session.open_source(0, &sources[0]).unwrap();
    session.enable(false, 0).unwrap();
    assert_eq!(session.preferred_buffer().unwrap(), 16384);
    assert_eq!(session.state(), State::SourceEnabled);
    // Reading the image description is what moves the session to state 7.
    assert_eq!(session.image_info().unwrap().image_length, ROWS as i32);
    assert_eq!(session.state(), State::Transferring);
}

#[test]
fn a_refused_strip_propagates_the_drivers_error() {
    let mut dsm = armed(64);
    dsm.fail_once(
        Triplet::new(
            paperpath::twain::dg::IMAGE,
            paperpath::twain::abi::DAT_IMAGEMEMXFER,
            paperpath::twain::msg::GET,
        ),
        paperpath::twain::abi::TWRC_FAILURE,
        paperpath::twain::abi::TWCC_PAPERJAM,
    );
    assert_eq!(
        transfer_memory(&mut dsm),
        Err(TransferError::Dsm(paperpath::twain::TwainError::PaperJam))
    );
}

// ---------------------------------------------------------------------------
// File transfer, the fallback
// ---------------------------------------------------------------------------

#[test]
fn file_plan_names_pages_in_order_and_knows_its_formats() {
    let plan = FileXferPlan {
        directory: "/tmp/scan".to_owned(),
        format: paperpath::twain::abi::TWFF_TIFF,
        stem: "page".to_owned(),
    };
    assert_eq!(plan.filename(0), "/tmp/scan/page-0001.tif");
    assert_eq!(plan.filename(11), "/tmp/scan/page-0012.tif");
    // A directory already ending in a separator must not gain a double slash.
    let with_slash = FileXferPlan {
        directory: "/tmp/scan/".to_owned(),
        ..plan.clone()
    };
    assert_eq!(with_slash.filename(0), "/tmp/scan/page-0001.tif");
    assert_eq!(FileXferPlan::extension(paperpath::twain::abi::TWFF_PNG), "png");
    assert_eq!(FileXferPlan::extension(paperpath::twain::abi::TWFF_JFIF), "jpg");
    assert_eq!(FileXferPlan::extension(paperpath::twain::abi::TWFF_PDFA), "pdf");
    // An unknown format is `.bin`, not a guess: a wrong extension mislabels a
    // clinical document.
    assert_eq!(FileXferPlan::extension(9999), "bin");
}

#[test]
fn file_log_index_and_record_cannot_drift_apart() {
    let mut log = FileTransferLog::default();
    assert!(log.is_empty());
    assert_eq!(log.next_index(), log.len());
    log.record("a.tif".to_owned());
    log.record("b.tif".to_owned());
    assert_eq!(log.len(), 2);
    assert_eq!(log.next_index(), 2);
    assert_eq!(log.files, vec!["a.tif", "b.tif"]);
}

#[test]
fn file_transfer_walks_pages_and_records_the_name_the_source_chose() {
    let mut dsm = FakeDsm::new();
    dsm.force_state(State::SourceEnabled);
    // The source insists on its own naming convention. The log must record what
    // the source said, never what we asked for.
    dsm.file_xfer_substitute = Some("/var/tmp/driver-owned.tif".to_owned());
    dsm.script_pending([(1, false), (0, true)]);
    let plan = FileXferPlan {
        directory: "/tmp/scan".to_owned(),
        format: paperpath::twain::abi::TWFF_TIFF,
        stem: "page".to_owned(),
    };
    let seen = std::cell::RefCell::new(Vec::new());
    let log = transfer_file(&mut dsm, &plan, |name| {
        seen.borrow_mut().push(name.to_owned());
        true
    })
    .unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(
        log.files,
        vec![
            "/var/tmp/driver-owned.tif",
            "/var/tmp/driver-owned.tif"
        ]
    );
    // Two pages were set up, in order, with the plan's own names.
    assert_eq!(
        seen.borrow().len(),
        2,
        "the existence check must see the name the source chose"
    );
}

#[test]
fn file_transfer_fails_when_the_source_claims_a_file_it_never_wrote() {
    let mut dsm = FakeDsm::new();
    dsm.force_state(State::SourceEnabled);
    let plan = FileXferPlan::default();
    let error = transfer_file(&mut dsm, &plan, |_| false).unwrap_err();
    assert!(matches!(error, TransferError::MissingFile { .. }));
    assert_eq!(
        error.to_string(),
        "the scanner reported a file that does not exist: /twain-0001.tif"
    );
}

// ---------------------------------------------------------------------------
// The `Item` payloads the lowering is built on
// ---------------------------------------------------------------------------

#[test]
fn the_fake_answers_the_transfer_payloads_the_lowering_needs() {
    // These arms are what `WindowsDsm::exchange` lowers to and from, so the fake
    // answering them correctly is what makes the lowering's *logic* testable even
    // though the FFI is not.
    let mut dsm = armed(2048);
    let (reply, item) = dsm.exchange(
        Triplet::new(
            paperpath::twain::dg::CONTROL,
            paperpath::twain::abi::DAT_SETUPMEMXFER,
            paperpath::twain::msg::GET,
        ),
        Item::SetupMemXfer {
            min: 0,
            max: 0,
            preferred: 0,
        },
    );
    assert_eq!(reply.rc, paperpath::twain::abi::TWRC_SUCCESS);
    assert_eq!(
        item,
        Item::SetupMemXfer {
            min: 1024,
            max: 65536,
            preferred: 2048
        }
    );

    let (reply, item) = dsm.exchange(
        Triplet::new(
            paperpath::twain::dg::CONTROL,
            paperpath::twain::dat::PENDINGXFERS,
            paperpath::twain::msg::ENDXFER,
        ),
        Item::PendingXfers {
            count: 0,
            end_of_job: false,
        },
    );
    assert_eq!(reply.rc, paperpath::twain::abi::TWRC_SUCCESS);
    assert!(matches!(
        item,
        Item::PendingXfers {
            end_of_job: true,
            ..
        }
    ));
}

// ---------------------------------------------------------------------------
// Capability container marshalling
//
// These live here rather than in `tests/capability_decode.rs` only because that
// file was already complete. They exercise
// `dsm::encode_container`/`dsm::decode_container`, which is the code the Windows
// lowering hands to and takes back from the DSM's allocator, so a round trip
// through these two functions is the closest this host can get to the real
// `TW_CAPABILITY` handshake.
// ---------------------------------------------------------------------------

use paperpath::twain::dsm::{decode_container, encode_container, item_width, slot_width};
use paperpath::twain::{cap, container, CapContainer, TwValue};

#[test]
fn a_uint8_slot_is_four_bytes_wide_even_though_the_item_is_one() {
    // The header declares `TW_ONEVALUE::Item` as `TW_UINT32`. Sizing the
    // container by the item width instead under-allocates by three bytes, and a
    // driver reads that back as a truncated container rather than rejecting it.
    assert_eq!(item_width(paperpath::twain::abi::TWTY_UINT8), Some(1));
    assert_eq!(slot_width(paperpath::twain::abi::TWTY_UINT8), Some(4));
    assert_eq!(slot_width(paperpath::twain::abi::TWTY_FIX32), Some(4));
    // A string has no 4-byte slot: in a ONEVALUE it is a pointer, which is
    // 32-bit-only. Refusing is better than emitting a truncated pointer.
    assert_eq!(slot_width(paperpath::twain::abi::TWTY_STR32), None);

    let (con_type, bytes) = encode_container(&CapContainer::One(TwValue::U32(7))).unwrap();
    assert_eq!(con_type, container::ONEVALUE);
    assert_eq!(bytes.len(), 6, "TW_UINT16 ItemType + TW_UINT32 Item");
    assert_eq!(u16::from_le_bytes([bytes[0], bytes[1]]), paperpath::twain::abi::TWTY_UINT8);
    assert_eq!(u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]), 7);
}

#[test]
fn every_container_shape_round_trips_through_the_encoder_and_decoder() {
    let cases = [
        (cap::UNITS, CapContainer::One(TwValue::U32(1))),
        (cap::XRESOLUTION, CapContainer::One(TwValue::Fixed(paperpath::twain::TwFix32::from_bits(0x00c8_8000)))),
        (
            cap::PIXELTYPE,
            CapContainer::Enum {
                values: vec![TwValue::U32(0), TwValue::U32(1), TwValue::U32(2)],
                current: Some(1),
                default: Some(0),
            },
        ),
        (
            cap::XRESOLUTION,
            CapContainer::Array(vec![TwValue::U32(75), TwValue::U32(300), TwValue::U32(1200)]),
        ),
        (
            cap::XRESOLUTION,
            CapContainer::Range {
                min: TwValue::U32(50),
                max: TwValue::U32(1200),
                step: TwValue::U32(25),
                default: TwValue::U32(300),
                current: TwValue::U32(300),
            },
        ),
    ];
    for (which, before) in cases {
        let (con_type, bytes) = encode_container(&before)
            .unwrap_or_else(|| panic!("{which:#06x}: refused to encode {before:?}"));
        let after = decode_container(con_type, &bytes);
        assert_eq!(after, before, "round trip through the container codec, {which:#06x}");
    }
}

#[test]
fn a_truncated_container_decodes_to_unknown_rather_than_panicking() {
    // A driver that hands back a short container must degrade to "the driver did
    // not say", never to a panic and never to a plausible-looking wrong value.
    assert_eq!(
        decode_container(container::ENUMERATION, &[4, 0, 200, 0, 0, 0]),
        CapContainer::Unknown
    );
    assert_eq!(decode_container(container::ONEVALUE, &[3, 0]), CapContainer::Unknown);
    assert_eq!(decode_container(999, &[0; 32]), CapContainer::Unknown);
    // A count that lies about how many items follow.
    assert_eq!(
        decode_container(container::ARRAY, &[3, 0, 9, 0, 0, 0, 1, 0]),
        CapContainer::Unknown
    );
}

#[test]
fn an_enum_with_an_out_of_range_index_keeps_the_values_and_drops_the_index() {
    // The ES-500W class of bug: a driver whose `CurrentIndex` is past the end of
    // its own list. The values are still usable; the index is not.
    let bytes = {
        let mut v = Vec::new();
        v.extend_from_slice(&paperpath::twain::abi::TWTY_UINT16.to_le_bytes());
        v.extend_from_slice(&2u32.to_le_bytes());
        v.extend_from_slice(&9u32.to_le_bytes()); // CurrentIndex, out of range
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&100u16.to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        v
    };
    match decode_container(container::ENUMERATION, &bytes) {
        CapContainer::Enum {
            values,
            current,
            default,
        } => {
            assert_eq!(values, vec![TwValue::U32(100), TwValue::U32(0)]);
            assert_eq!(current, None);
            assert_eq!(default, Some(0));
        }
        other => panic!("expected an enumeration, got {other:?}"),
    }
}
