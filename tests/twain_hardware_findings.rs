//! Regressions pinned from the first run against real hardware
//! (2026-12-11: x86_64 Windows, `TWAINDSM.dll`, Ambir nScan 690gt).
//!
//! Every test here encodes something the portable suite had *agreed with itself*
//! about and a real source contradicted. The pattern is worth knowing: the
//! earlier tests round-tripped this crate's encoder through this crate's
//! decoder, so a symmetric mistake - both sides wrong the same way - passed.
//! The byte strings below are therefore written out by hand from the layouts in
//! `twain.h`, and where noted are what the scanner actually sent.

// The TWAIN module only exists on 64-bit targets.
#![cfg(target_pointer_width = "64")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::cast_possible_truncation)]

use std::time::Duration;
use paperpath::twain::dsm::{
    FakeDsm, ImageInfo, ScriptedStrip, Session, Triplet, decode_container, encode_set, item_width,
};
use paperpath::twain::{CapContainer, TwFix32, TwValue, TwainError, TwainRequest, abi, cap, dat, dg, msg};

#[test]
fn fix32_is_whole_first_in_memory_not_a_little_endian_16_16_integer() {
    // `struct { TW_INT16 Whole; TW_UINT16 Frac; }` - 300.0 is `2C 01 00 00`.
    // Read as one little-endian i32 that is Whole = 0, Frac = 300: 0.0046 dpi,
    // which is how the scanner's whole resolution list decoded to nothing.
    let one_value = [abi::TWTY_FIX32 as u8, 0, 0x2c, 0x01, 0x00, 0x00];
    assert_eq!(
        decode_container(abi::TWON_ONEVALUE, &one_value),
        CapContainer::One(TwValue::Fixed(TwFix32 { whole: 300, frac: 0 }))
    );
    // And the same bytes on the way out.
    assert_eq!(
        encode_set(
            cap::XRESOLUTION,
            &CapContainer::One(TwValue::Fixed(TwFix32 { whole: 300, frac: 0 }))
        ),
        Some((abi::TWON_ONEVALUE, one_value.to_vec()))
    );
    // 4.32 inches, the scanner's ICAP_PHYSICALWIDTH: Whole = 4, Frac = 20972.
    let width = [abi::TWTY_FIX32 as u8, 0, 0x04, 0x00, 0xec, 0x51];
    let CapContainer::One(value) = decode_container(abi::TWON_ONEVALUE, &width) else {
        panic!("not a one-value");
    };
    assert!((value.as_f64().unwrap() - 4.32).abs() < 0.001);
}

#[test]
fn tw_bool_is_two_bytes_so_a_bool_enumeration_keeps_its_true() {
    assert_eq!(item_width(abi::TWTY_BOOL), Some(2));
    // CAP_INDICATORS as the scanner sent it: {FALSE, TRUE}, current = default = 1.
    let bytes = [
        abi::TWTY_BOOL as u8, 0, // ItemType
        2, 0, 0, 0, // NumItems
        1, 0, 0, 0, // CurrentIndex
        1, 0, 0, 0, // DefaultIndex
        0, 0, // FALSE
        1, 0, // TRUE
    ];
    let decoded = decode_container(abi::TWON_ENUMERATION, &bytes);
    assert_eq!(
        decoded,
        CapContainer::Enum {
            values: vec![TwValue::Bool(false), TwValue::Bool(true)],
            current: Some(1),
            default: Some(1),
        }
    );
    assert_eq!(decoded.current(), Some(&TwValue::Bool(true)));
}

#[test]
fn a_set_uses_the_capabilitys_own_item_type_not_the_narrowest_that_fits() {
    // ICAP_XFERMECH = TWSX_MEMORY is a TW_UINT16 however small 2 is.
    assert_eq!(
        encode_set(abi::ICAP_XFERMECH, &CapContainer::One(TwValue::U32(2))),
        Some((abi::TWON_ONEVALUE, vec![abi::TWTY_UINT16 as u8, 0, 2, 0, 0, 0]))
    );
    assert_eq!(
        encode_set(cap::UNITS, &CapContainer::One(TwValue::U32(0))),
        Some((abi::TWON_ONEVALUE, vec![abi::TWTY_UINT16 as u8, 0, 0, 0, 0, 0]))
    );
    // CAP_XFERCOUNT = -1 ("all pages") is a TW_INT16 and must survive the sign.
    assert_eq!(
        encode_set(abi::CAP_XFERCOUNT, &CapContainer::One(TwValue::I32(-1))),
        Some((abi::TWON_ONEVALUE, vec![abi::TWTY_INT16 as u8, 0, 0xff, 0xff, 0, 0]))
    );
    assert_eq!(
        encode_set(abi::CAP_INDICATORS, &CapContainer::One(TwValue::Bool(true))),
        Some((abi::TWON_ONEVALUE, vec![abi::TWTY_BOOL as u8, 0, 1, 0, 0, 0]))
    );
}

/// A fake with everything `acquire_images` negotiates, and one 4x4 gray page
/// delivered as two strips.
fn scanner() -> FakeDsm {
    const TOP: &[u8] = &[1, 2, 3, 4, 5, 6, 7, 8];
    const BOTTOM: &[u8] = &[9, 10, 11, 12, 13, 14, 15, 16];
    let mut dsm = FakeDsm::new();
    dsm.add_source("Test Source");
    dsm.set_current(cap::UICONTROLLABLE, abi::TWON_ONEVALUE, vec![TwValue::Bool(true)]);
    dsm.set_current(cap::UNITS, abi::TWON_ONEVALUE, vec![TwValue::U32(0)]);
    dsm.script_mem_xfer(8, 64, 8);
    dsm.script_image_info(ImageInfo {
        x_resolution: TwFix32 { whole: 300, frac: 0 },
        y_resolution: TwFix32 { whole: 300, frac: 0 },
        image_width: 4,
        image_length: 4,
        samples_per_pixel: 1,
        bits_per_pixel: 8,
        planar: false,
        pixel_type: 1,
        compression: 0,
    });
    dsm.script_strips([
        ScriptedStrip {
            bytes: TOP,
            bytes_per_row: 4,
            columns: 4,
            rows: 2,
            x_offset: 0,
            y_offset: 0,
            end_of_list: false,
        },
        ScriptedStrip {
            bytes: BOTTOM,
            bytes_per_row: 4,
            columns: 4,
            rows: 2,
            x_offset: 0,
            y_offset: 2,
            end_of_list: true,
        },
    ]);
    dsm
}

fn open(dsm: FakeDsm) -> Session<FakeDsm> {
    let mut session = Session::new(dsm);
    session.open_dsm(0).unwrap();
    let sources = session.enumerate().unwrap();
    session.open_source(0, &sources[0]).unwrap();
    session
}

fn request() -> TwainRequest {
    TwainRequest {
        device_id: "Test Source".to_owned(),
        source: "Flatbed".to_owned(),
        mode: "Gray".to_owned(),
        resolution: 300,
    }
}

#[test]
fn a_headless_acquire_is_enableds_and_never_enabledsuionly() {
    // MSG_ENABLEDSUIONLY opens the source's settings dialog and never
    // transfers. The headless acquire is MSG_ENABLEDS with ShowUI = FALSE.
    let mut session = open(scanner());
    session.enable(false, 0).unwrap();
    let calls = &session.dsm().calls;
    assert!(calls.contains(&Triplet::new(dg::CONTROL, dat::USERINTERFACE, msg::ENABLEDS)));
    assert!(!calls.contains(&Triplet::new(dg::CONTROL, dat::USERINTERFACE, msg::ENABLEDSUIONLY)));
}

#[test]
fn the_whole_acquire_sequence_returns_the_page_with_its_delivered_resolution() {
    let mut session = open(scanner());
    let pages = session.acquire_images(&request(), Duration::from_secs(1)).unwrap();
    assert_eq!(pages.len(), 1);
    assert_eq!(pages[0].bytes, (1..=16).collect::<Vec<u8>>());
    assert_eq!(pages[0].strips, 2);
    assert_eq!(pages[0].info.x_resolution, TwFix32 { whole: 300, frac: 0 });

    // Memory transfer was selected before the source was enabled, and the
    // source was disabled afterwards.
    let calls = &session.dsm().calls;
    let position = |triplet: Triplet| calls.iter().position(|call| *call == triplet).unwrap();
    let set = position(Triplet::new(dg::CONTROL, dat::CAPABILITY, msg::SET));
    let enable = position(Triplet::new(dg::CONTROL, dat::USERINTERFACE, msg::ENABLEDS));
    let disable = position(Triplet::new(dg::CONTROL, dat::USERINTERFACE, msg::DISABLEDS));
    assert!(set < enable && enable < disable);
}

#[test]
fn a_setting_the_source_silently_ignores_fails_the_acquire_instead_of_scanning_wrong() {
    // TWRC_SUCCESS and nothing changed - the nScan does exactly this for
    // CAP_FEEDERENABLED. For resolution or pixel type that would be the wrong
    // page, so the read-back turns it into an error before any paper moves.
    let mut dsm = scanner();
    dsm.set_current(
        cap::XRESOLUTION,
        abi::TWON_ONEVALUE,
        vec![TwValue::Fixed(TwFix32 { whole: 200, frac: 0 })],
    );
    dsm.set_current(abi::ICAP_XFERMECH, abi::TWON_ONEVALUE, vec![TwValue::U32(2)]);
    dsm.set_current(cap::PIXELTYPE, abi::TWON_ONEVALUE, vec![TwValue::U32(1)]);
    dsm.ignore_all_sets = true;
    let mut session = open(dsm);
    let outcome = session.acquire_images(&request(), Duration::from_secs(1));
    assert!(
        matches!(&outcome, Err(TwainError::SourceRejected { cap, .. }) if cap == "ICAP_XRESOLUTION"),
        "{outcome:?}"
    );
    assert!(!session
        .dsm()
        .calls
        .contains(&Triplet::new(dg::CONTROL, dat::USERINTERFACE, msg::ENABLEDS)));
}

#[test]
fn a_source_that_cannot_hide_its_dialog_is_refused_before_anything_is_enabled() {
    let mut dsm = scanner();
    dsm.remove_capability(cap::UICONTROLLABLE);
    let mut session = open(dsm);
    assert!(matches!(
        session.acquire_images(&request(), Duration::from_secs(1)),
        Err(TwainError::NotImplemented { .. })
    ));
}

#[test]
fn a_duplex_request_the_source_ignores_is_an_error_not_a_fronts_only_scan() {
    // The same silent-success driver, asked for both sides: one side per sheet
    // is a missing page, so the duplex switch is decided by its read-back.
    let mut dsm = scanner();
    dsm.set_current(abi::ICAP_XFERMECH, abi::TWON_ONEVALUE, vec![TwValue::U32(2)]);
    dsm.set_current(cap::DUPLEXENABLED, abi::TWON_ONEVALUE, vec![TwValue::Bool(false)]);
    dsm.ignore_all_sets = true;
    let mut session = open(dsm);
    let duplex = TwainRequest {
        source: "ADF Duplex".to_owned(),
        ..request()
    };
    let outcome = session.acquire_images(&duplex, Duration::from_secs(1));
    assert!(
        matches!(&outcome, Err(TwainError::SourceRejected { cap, .. }) if cap == "CAP_DUPLEXENABLED"),
        "{outcome:?}"
    );
}

#[test]
fn an_empty_paper_path_the_source_can_see_is_paper_empty_before_enabling() {
    // nScan 690gt with no card: CAP_PAPERDETECTABLE = TRUE, CAP_FEEDERLOADED =
    // FALSE, and MSG_ENABLEDS would fail six seconds later with the generic
    // TWCC_OPERATIONERROR.
    let mut dsm = scanner();
    dsm.set_current(abi::CAP_PAPERDETECTABLE, abi::TWON_ONEVALUE, vec![TwValue::Bool(true)]);
    dsm.set_current(cap::FEEDERLOADED, abi::TWON_ONEVALUE, vec![TwValue::Bool(false)]);
    let mut session = open(dsm);
    assert_eq!(
        session.acquire_images(&request(), Duration::from_secs(1)),
        Err(TwainError::PaperEmpty)
    );
    assert!(!session
        .dsm()
        .calls
        .contains(&Triplet::new(dg::CONTROL, dat::USERINTERFACE, msg::ENABLEDS)));
}

#[test]
fn feeder_loaded_false_is_not_trusted_from_a_source_that_cannot_detect_paper() {
    let mut dsm = scanner();
    dsm.set_current(cap::FEEDERLOADED, abi::TWON_ONEVALUE, vec![TwValue::Bool(false)]);
    let mut session = open(dsm);
    assert_eq!(session.acquire_images(&request(), Duration::from_secs(1)).unwrap().len(), 1);
}
