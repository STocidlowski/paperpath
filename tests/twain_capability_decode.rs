//! Capability decoding: `TW_RANGE` / `TW_ENUMERATION` / `TW_ARRAY` /
//! `TWON_ONEVALUE` into the ascending-resolution model, and the stubborn-driver
//! behaviours the failure catalogue names.
//!
//! All of this runs on Linux through [`FakeDsm`], which is the point of the
//! `DsmEntry` seam.

// The TWAIN module only exists on 64-bit targets.
#![cfg(target_pointer_width = "64")]

//! Integration test, so the package's `[lints]` block applies to it as well.
//! `unwrap_used`/`expect_used`/`panic` are denied there and stay denied in
//! `src/`; a test that fails should say which assertion failed, and `unwrap` on
//! a fixture is the clearest way to say it, so they are allowed here rather than
//! the crate's lints being loosened.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]


use paperpath::twain::dsm::{FakeDsm, Session};
use paperpath::twain::{
    CapContainer, TwFix32, TwValue, TwainError, cap, container, dat, dg, msg,
};

/// Script a source that is open and ready to answer capability reads.
fn open_session(dsm: FakeDsm) -> Session<FakeDsm> {
    let mut session = Session::new(dsm);
    session.open_dsm(0).expect("open dsm");
    let sources = session.enumerate().expect("enumerate");
    assert!(!sources.is_empty(), "the fixture needs a source");
    session.open_source(0, &sources[0]).expect("open source");
    session
}

fn dsm_with_source() -> FakeDsm {
    let mut dsm = FakeDsm::new();
    dsm.add_source("Epson ES-400");
    dsm
}

#[test]
fn an_enumeration_decodes_ascending_and_deduped() {
    let mut dsm = dsm_with_source();
    // Sent out of order and with a duplicate, because drivers do.
    dsm.set_current(
        cap::XRESOLUTION,
        container::ENUMERATION,
        vec![
            TwValue::U32(600),
            TwValue::U32(100),
            TwValue::U32(300),
            TwValue::U32(100),
        ],
    );
    let mut session = open_session(dsm);
    let resolutions = session
        .get_capability(cap::XRESOLUTION)
        .expect("ICAP_XRESOLUTION");
    assert_eq!(
        paperpath::twain::resolutions_from_cap(&resolutions, paperpath::twain::TwUnit::Inches),
        vec![100, 300, 600],
        "ascending and deduplicated, whatever order the driver sent"
    );
}

#[test]
fn a_range_is_reduced_to_the_ladder_inside_it() {
    // TWAIN's TW_RANGE has *named* MinValue/MaxValue/StepSize/DefaultValue/
    // CurrentValue. WIA smuggles the same into positional slots, which is how an
    // ES-500W ended up advertising "2 dpi" when element [0] was a count. The
    // named fields make that class of bug impossible — do not reintroduce
    // positional guessing.
    let range = CapContainer::Range {
        min: TwValue::U32(100),
        max: TwValue::U32(600),
        step: TwValue::U32(1),
        default: TwValue::U32(300),
        current: TwValue::U32(200),
    };
    assert_eq!(
        paperpath::twain::resolutions_from_cap(&range, paperpath::twain::TwUnit::Inches),
        vec![100, 150, 200, 300, 400, 600]
    );

    // A step the driver means: only multiples of 100 above the minimum.
    let stepped = CapContainer::Range {
        min: TwValue::U32(100),
        max: TwValue::U32(600),
        step: TwValue::U32(100),
        default: TwValue::U32(300),
        current: TwValue::U32(200),
    };
    assert_eq!(
        paperpath::twain::resolutions_from_cap(&stepped, paperpath::twain::TwUnit::Inches),
        vec![100, 200, 300, 400, 600]
    );

    // A zero step divides nothing and filters nothing.
    let no_step = CapContainer::Range {
        min: TwValue::U32(100),
        max: TwValue::U32(600),
        step: TwValue::U32(0),
        default: TwValue::U32(300),
        current: TwValue::U32(200),
    };
    assert_eq!(
        paperpath::twain::resolutions_from_cap(&no_step, paperpath::twain::TwUnit::Inches),
        vec![100, 150, 200, 300, 400, 600]
    );
}

#[test]
fn a_range_carries_current_and_default_as_named_fields() {
    // The TWAIN advantage over WIA, pinned: `current` is `CurrentValue`, not a
    // positional guess.
    let range = CapContainer::Range {
        min: TwValue::U32(75),
        max: TwValue::U32(1200),
        step: TwValue::U32(25),
        default: TwValue::U32(200),
        current: TwValue::U32(300),
    };
    assert_eq!(range.current(), Some(&TwValue::U32(300)));
}

#[test]
fn an_enumeration_current_is_an_index_not_a_value() {
    let enumeration = CapContainer::Enum {
        values: vec![TwValue::U32(100), TwValue::U32(300), TwValue::U32(600)],
        current: Some(1),
        default: Some(0),
    };
    assert_eq!(enumeration.current(), Some(&TwValue::U32(300)));

    // A driver that sends an out-of-range index must not panic, and must not be
    // answered with a guess: falling back to values[0] would report a native dpi
    // the driver never nominated, which is a fabricated spec number. `None` is
    // the honest "did not say", and the set is still complete either way.
    let broken = CapContainer::Enum {
        values: vec![TwValue::U32(100), TwValue::U32(300), TwValue::U32(600)],
        current: Some(99),
        default: Some(0),
    };
    assert_eq!(broken.current(), None, "an out-of-range index is not a value");
    assert_eq!(broken.values().len(), 3, "the set survives a bad index");
}

#[test]
fn onevalue_yields_no_set_because_it_is_not_a_set() {
    // A driver answering TWON_ONEVALUE told you its *current* resolution, not the set
    // it accepts. Under this crate's convention that is "did not enumerate", i.e.
    // empty — the caller falls back to the ladder capped at optical_dpi.
    let one = CapContainer::One(TwValue::U32(300));
    assert_eq!(
        paperpath::twain::resolutions_from_cap(&one, paperpath::twain::TwUnit::Inches),
        Vec::<u32>::new(),
        "a single current value is not a list of accepted values"
    );
    // ...but it is still the current value, and optical_dpi reads it that way.
    assert_eq!(one.current(), Some(&TwValue::U32(300)));
}

#[test]
fn a_fix32_resolution_is_converted_out_of_the_source_units() {
    // A centimetre-based source reporting 118.11 dpi-as-per-cm means 300 dpi.
    // Asserted as an exact number because the failure mode is a silent x2.54.
    let per_cm = CapContainer::Enum {
        values: vec![
            TwValue::Fixed(TwFix32 { whole: 118, frac: 7209 }),
            TwValue::Fixed(TwFix32 { whole: 39, frac: 24248 }),
        ],
        current: Some(0),
        default: Some(0),
    };
    assert_eq!(
        paperpath::twain::resolutions_from_cap(&per_cm, paperpath::twain::TwUnit::Centimeters),
        vec![100, 300],
        "118.11 and 39.37 per cm are 300 and 100 dpi"
    );
    // Read as inches, the same values would be 118 and 39 — the bug.
    assert_eq!(
        paperpath::twain::resolutions_from_cap(&per_cm, paperpath::twain::TwUnit::Inches),
        vec![39, 118]
    );
}

#[test]
fn a_centimetre_range_is_bounded_not_grid_filtered() {
    // A cm source's StepSize is in cm, so its grid is 0.635 dpi steps that no
    // standard resolution ever lands on. Filtering on that grid would report
    // "unknown" for a driver that said plenty, so the bounds still apply and the
    // grid does not.
    let range = CapContainer::Range {
        // 3.937 cm = 10 dpi, 76.125 cm = 193.4 dpi, step 0.25 cm = 0.635 dpi.
        min: TwValue::Fixed(TwFix32 { whole: 3, frac: 61407 }),
        max: TwValue::Fixed(TwFix32 { whole: 76, frac: 8192 }),
        step: TwValue::Fixed(TwFix32 { whole: 0, frac: 16384 }),
        default: TwValue::U32(0),
        current: TwValue::U32(0),
    };
    assert_eq!(
        paperpath::twain::resolutions_from_cap(&range, paperpath::twain::TwUnit::Centimeters),
        vec![75, 100, 150],
        "the bounds must survive a grid no ladder step can land on"
    );
    // The same numbers read as inches would be a different list entirely, which
    // is the unit error this pins.
    assert_eq!(
        paperpath::twain::resolutions_from_cap(&range, paperpath::twain::TwUnit::Inches),
        vec![75],
        "the same numbers read as inches bracket only 75 - the unit is the whole answer"
    );
}

#[test]
fn an_unsupported_capability_degrades_to_unknown_not_an_error() {
    // Old sources implement a subset of the capability set. A missing
    // ICAP_XRESOLUTION is "unknown resolutions", which the caller falls back on —
    // not a failed capability read, and certainly not an empty picker.
    let mut dsm = dsm_with_source();
    dsm.remove_capability(cap::XRESOLUTION);
    let mut session = open_session(dsm);
    assert!(matches!(
        session.get_capability(cap::XRESOLUTION),
        Err(TwainError::SourceRejected { .. })
    ));
    let caps = session.capabilities().expect("capabilities still succeed");
    assert!(
        caps.resolutions.is_empty(),
        "empty means 'the driver did not say', never 'the device can do nothing'"
    );
}

#[test]
fn a_capability_read_before_the_source_is_open_is_a_protocol_error() {
    // TWAIN capability operations are legal from state 4. Asking earlier is this
    // crate's mistake, not the driver's, so it is caught before the call.
    let mut dsm = FakeDsm::new();
    dsm.add_source("Epson ES-400");
    let mut session = Session::new(dsm);
    assert!(matches!(
        session.get_capability(cap::XRESOLUTION),
        Err(TwainError::Protocol { .. })
    ));
    assert!(
        !session.dsm().calls.iter().any(|call| call.dat == dat::CAPABILITY),
        "the illegal call must never reach the DSM"
    );
}

#[test]
fn a_driver_that_accepts_a_write_and_ignores_it_is_caught_by_the_readback() {
    // The catalogue's §4.3 driver: every MSG_SET returns success and nothing
    // changes. Read-back-after-write is the only mechanism that notices, which is
    // why set_capability always reads back.
    let mut dsm = dsm_with_source();
    dsm.set_current(cap::UNITS, container::ONEVALUE, vec![TwValue::U32(1)]);
    dsm.ignore_all_sets = true;
    let mut session = open_session(dsm);

    let readback = session
        .set_capability(cap::UNITS, TwValue::U32(0))
        .expect("the driver said success");
    assert_eq!(
        readback,
        Some(TwValue::U32(1)),
        "the readback must report what the source will actually do (centimetres), \
         not what was asked for"
    );
}

#[test]
fn checkstatus_is_not_an_error_and_forces_a_readback() {
    // TWRC_CHECKSTATUS: the protocol *permits* the driver to substitute a
    // different value and signal it only through the return code. So it is not a
    // failure, and the value the caller must use is the one read back.
    let mut dsm = dsm_with_source();
    dsm.substitute_on_set = Some(TwValue::U32(200));
    let mut session = open_session(dsm);
    let readback = session
        .set_capability(cap::XRESOLUTION, TwValue::U32(300))
        .expect("CHECKSTATUS is not a failure");
    assert_eq!(readback, Some(TwValue::U32(200)), "the driver substituted 200");
}

#[test]
fn a_capability_refused_with_badcaps_is_reported_not_interpreted() {
    // Pre-1.7 sources return TWCC_BADCAP for three different causes, so the
    // mapping must not pretend to know which one it was.
    let mut dsm = dsm_with_source();
    dsm.fail_once(
        paperpath::twain::dsm::Triplet::new(dg::CONTROL, dat::CAPABILITY, msg::GET),
        paperpath::twain::rc::FAILURE,
        paperpath::twain::cc::BADCAP,
    );
    let mut session = open_session(dsm);
    let error = session
        .get_capability(cap::XRESOLUTION)
        .expect_err("a refused capability is an error at this layer");
    assert!(matches!(error, TwainError::SourceRejected { .. }));
    assert_eq!(
        paperpath::twain::classify(paperpath::twain::rc::FAILURE, paperpath::twain::cc::BADCAP),
        Some(TwainError::SourceRejected {
            cap: String::new(),
            detail: "TWCC_BADCAP".to_owned()
        }),
        "the condition code is named, never resolved into a cause"
    );
}

#[test]
fn modes_come_out_in_the_sane_order_whatever_order_the_driver_sent() {
    let mut dsm = dsm_with_source();
    // TWPT_RGB=2, TWPT_GRAY=1, TWPT_BW=0 — sent high to low.
    dsm.set_current(
        cap::PIXELTYPE,
        container::ENUMERATION,
        vec![TwValue::U32(2), TwValue::U32(1), TwValue::U32(0)],
    );
    let mut session = open_session(dsm);
    let pixeltype = session.get_capability(cap::PIXELTYPE).expect("pixeltype");
    assert_eq!(
        paperpath::twain::modes_from_cap(&pixeltype),
        vec!["Lineart", "Gray", "Color"]
    );
}

#[test]
fn a_pixel_type_this_crate_cannot_request_is_not_offered() {
    // TWPT_CMYK (5) and TWPT_PALETTE (3) are real values a driver may advertise;
    // acquire has no way to ask for either, so listing them would put an unusable
    // choice in front of an operator. Same rule as the WIA module's
    // `modes_from_attribute`, which drops WIA_DATA_RAW_RGB for the same reason.
    let container = CapContainer::Array(vec![
        TwValue::U32(1),
        TwValue::U32(5),
        TwValue::U32(3),
    ]);
    assert_eq!(paperpath::twain::modes_from_cap(&container), vec!["Gray"]);
    assert_eq!(
        paperpath::twain::modes_from_cap(&CapContainer::Unknown),
        Vec::<String>::new(),
        "empty means the driver did not say"
    );
}

#[test]
fn optical_dpi_comes_from_the_native_resolution_in_source_units() {
    let mut dsm = dsm_with_source();
    dsm.set_current(
        cap::XNATIVERESOLUTION,
        container::ONEVALUE,
        vec![TwValue::Fixed(TwFix32 { whole: 1200, frac: 0 })],
    );
    let mut session = open_session(dsm);
    let caps = session.capabilities().expect("capabilities");
    assert_eq!(caps.optical_dpi, 1200);
}

#[test]
fn a_missing_native_resolution_is_zero_which_means_assumed() {
    // The inherited convention: optical_dpi == 0 is the honest signal that the
    // ceiling is assumed rather than measured. TWAIN can honour this more often
    // than WIA could, because ICAP_XNATIVERESOLUTION exists at all.
    let mut dsm = dsm_with_source();
    dsm.remove_capability(cap::XNATIVERESOLUTION);
    let mut session = open_session(dsm);
    assert_eq!(session.capabilities().expect("caps").optical_dpi, 0);
}

#[test]
fn a_bool_capability_sent_as_an_integer_is_still_read_as_a_bool() {
    // Drivers send TW_BOOL capabilities as 0/1 integers. Refusing to read them
    // would silently report "no feeder" on a scanner that has one.
    for value in [TwValue::Bool(true), TwValue::U32(1), TwValue::I32(1)] {
        assert_eq!(value.as_bool(), Some(true), "{value:?}");
    }
    for value in [TwValue::Bool(false), TwValue::U32(0), TwValue::I32(0)] {
        assert_eq!(value.as_bool(), Some(false), "{value:?}");
    }
    assert_eq!(TwValue::Str("yes".to_owned()).as_bool(), None);
}

#[test]
fn a_negative_capability_value_never_becomes_a_resolution() {
    // ICAP_BRIGHTNESS and ICAP_XOFFSET are legitimately negative; a resolution
    // is not. as_f64 refuses negatives so a signed value cannot become a huge
    // unsigned dpi through two's complement.
    assert_eq!(TwValue::I32(-1).as_f64(), None);
    assert_eq!(
        TwValue::Fixed(TwFix32 { whole: -1, frac: 0 }).as_f64(),
        None
    );
    assert_eq!(
        paperpath::twain::resolutions_from_cap(
            &CapContainer::Array(vec![TwValue::I32(-1), TwValue::U32(300)]),
            paperpath::twain::TwUnit::Inches
        ),
        vec![300]
    );
}
