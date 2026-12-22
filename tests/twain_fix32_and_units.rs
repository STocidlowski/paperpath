//! `TW_FIX32` and the unit conversions.
//!
//! This is the silent-bug class: a unit or fixed-point mistake is a factor of
//! 2.54 or 72, it never throws, and the scan just comes back the wrong size. So
//! every number here is asserted exactly, and the negative cases are asserted
//! because they are the ones a positive-only test cannot catch.

// The TWAIN module only exists on 64-bit targets.
#![cfg(target_pointer_width = "64")]

//! Integration test, so the package's `[lints]` block applies to it as well.
//! `unwrap_used`/`expect_used`/`panic` are denied there and stay denied in
//! `src/`; a test that fails should say which assertion failed, and `unwrap` on
//! a fixture is the clearest way to say it, so they are allowed here rather than
//! the crate's lints being loosened.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]


use paperpath::twain::{
    TwFix32, TwUnit, dpi_from_per_unit, dpi_to_u32, f64_to_fix32, fix32_to_f64, per_unit_from_dpi,
    units_per_inch,
};

#[test]
fn fix32_is_whole_plus_unsigned_fraction() {
    // The definition: value = Whole + Frac/65536, with Frac unsigned.
    assert_eq!(
        fix32_to_f64(TwFix32 { whole: 300, frac: 0 }),
        300.0,
        "a whole resolution, the common case"
    );
    assert_eq!(
        fix32_to_f64(TwFix32 {
            whole: 0,
            frac: 32768
        }),
        0.5
    );
    assert_eq!(
        fix32_to_f64(TwFix32 {
            whole: 1,
            frac: 32768
        }),
        1.5
    );
}

#[test]
fn negative_fix32_negates_the_whole_part_only() {
    // -0.5 is Whole = -1, Frac = 32768 — NOT Whole = -1, Frac = -32768 (which
    // is not even representable, Frac being TW_UINT16). A conversion that
    // negates both halves is correct for every positive value a test is likely
    // to use and wrong here. Real negative values exist: ICAP_BRIGHTNESS,
    // ICAP_XOFFSET, TW_FRAME coordinates.
    assert_eq!(
        fix32_to_f64(TwFix32 {
            whole: -1,
            frac: 32768
        }),
        -0.5
    );
    assert_eq!(
        fix32_to_f64(TwFix32 {
            whole: -300,
            frac: 0
        }),
        -300.0
    );
    assert_eq!(
        fix32_to_f64(TwFix32 {
            whole: -1,
            frac: 0
        }),
        -1.0,
        "the boundary a both-halves-negated implementation gets wrong"
    );
    assert_eq!(
        fix32_to_f64(TwFix32 {
            whole: -2,
            frac: 16384
        }),
        -1.75
    );
}

#[test]
fn fix32_round_trips_through_its_raw_32_bit_form() {
    // The raw form is the definition the sign convention falls out of, so
    // round-tripping it is what pins the layout: Whole high half, Frac low half.
    for (whole, frac) in [
        (300i16, 0u16),
        (0, 32768),
        (-1, 32768),
        (-300, 0),
        (i16::MIN, 0),
        (i16::MAX, u16::MAX),
        (-1, u16::MAX),
    ] {
        let value = TwFix32 { whole, frac };
        assert_eq!(
            TwFix32::from_bits(value.to_bits()),
            value,
            "round trip of {whole}+{frac}/65536"
        );
    }
    // -1 in raw form is Whole = -1, Frac = 65535, i.e. -1/65536.
    assert_eq!(TwFix32::from_bits(-1), TwFix32 { whole: -1, frac: 65535 });
    assert!((fix32_to_f64(TwFix32::from_bits(-1)) + 1.0 / 65536.0).abs() < 1e-12);
}

#[test]
fn f64_to_fix32_saturates_instead_of_wrapping() {
    assert_eq!(f64_to_fix32(0.5), TwFix32 { whole: 0, frac: 32768 });
    assert_eq!(f64_to_fix32(-0.5), TwFix32 { whole: -1, frac: 32768 });
    // Past the TW_INT16 whole range the raw form saturates; wrapping a
    // resolution into a negative one would be worse than clamping it.
    assert_eq!(f64_to_fix32(1e9).to_bits(), i32::MAX);
    assert_eq!(f64_to_fix32(-1e9).to_bits(), i32::MIN);
}

#[test]
fn unit_factors_are_the_exact_defined_numbers() {
    // Asserted as exact values, not approximate, because these are definitions:
    // 2.54 cm per inch since 1959, 72 points per inch (PostScript DTP point),
    // 6 picas per inch, 1440 twips per inch, 25.4 mm per inch.
    assert_eq!(units_per_inch(TwUnit::Inches), 1.0);
    assert_eq!(units_per_inch(TwUnit::Centimeters), 2.54);
    assert_eq!(units_per_inch(TwUnit::Millimeters), 25.4);
    // 72 points fit in an inch, so a dots-per-point resolution is multiplied by
    // 72. An earlier version of `units_per_inch` had this and Twips inverted;
    // the pica assertion is what caught it.
    assert_eq!(units_per_inch(TwUnit::Points), 72.0);
    assert_eq!(units_per_inch(TwUnit::Picas), 6.0);
    assert_eq!(units_per_inch(TwUnit::Twips), 1440.0);
    // TWUN_PIXELS: a resolution already counted in dots is dots per inch.
    assert_eq!(units_per_inch(TwUnit::Pixels), 1.0);
    assert!(units_per_inch(TwUnit::Other(99)).is_nan());
}

#[test]
fn centimetres_are_multiplied_by_2_54_not_left_alone() {
    // The x2.54 bug: a source whose ICAP_UNITS is centimetres answering 118.11
    // means 300 dpi. Reading it as 118 would be a 2.5x resolution error that
    // produces no error at all.
    assert_eq!(dpi_to_u32(dpi_from_per_unit(118.11, TwUnit::Centimeters)), Some(300));
    assert_eq!(dpi_to_u32(dpi_from_per_unit(39.37, TwUnit::Centimeters)), Some(100));
    assert_eq!(dpi_from_per_unit(100.0, TwUnit::Inches), 100.0);
    assert_eq!(dpi_from_per_unit(100.0, TwUnit::Pixels), 100.0);
}

#[test]
fn points_and_twips_are_the_x72_class_of_error() {
    // A point is 1/72 inch, so 300 dpi is 4.1667 dots per point; a twip is
    // 1/1440 inch, so 300 dpi is 0.2083 dots per twip. A source reporting
    // resolution in points and being read as inches is off by 72, which is not a
    // rounding difference - it is the scan arriving at postage-stamp size.
    assert!((dpi_from_per_unit(300.0 / 72.0, TwUnit::Points) - 300.0).abs() < 1e-9);
    assert!((dpi_from_per_unit(300.0 / 1440.0, TwUnit::Twips) - 300.0).abs() < 1e-9);
    assert_eq!(dpi_to_u32(dpi_from_per_unit(50.0, TwUnit::Picas)), Some(300));
}

#[test]
fn writing_a_resolution_back_divides_by_the_unit() {
    // The inverse direction matters just as much: ICAP_XRESOLUTION must be
    // written in ICAP_UNITS units, so 300 dpi to a centimetre source is 118.11.
    assert!((per_unit_from_dpi(300.0, TwUnit::Centimeters) - 118.110_236_2).abs() < 1e-6);
    assert_eq!(per_unit_from_dpi(300.0, TwUnit::Inches), 300.0);
    assert_eq!(per_unit_from_dpi(300.0, TwUnit::Pixels), 300.0);
    assert!((per_unit_from_dpi(300.0, TwUnit::Points) - 300.0 / 72.0).abs() < 1e-9);
    assert!((per_unit_from_dpi(300.0, TwUnit::Twips) - 300.0 / 1440.0).abs() < 1e-12);
    // An unknown unit must not become a division by zero or a NaN write.
    assert_eq!(per_unit_from_dpi(300.0, TwUnit::Other(99)), 300.0);
}

#[test]
fn dpi_rounding_refuses_nonsense_rather_than_clamping_it() {
    assert_eq!(dpi_to_u32(299.6), Some(300));
    assert_eq!(dpi_to_u32(0.4), None, "zero is not a resolution");
    assert_eq!(dpi_to_u32(0.0), None);
    assert_eq!(dpi_to_u32(-300.0), None, "a negative dpi must not become a large one");
    assert_eq!(dpi_to_u32(f64::NAN), None);
    assert_eq!(dpi_to_u32(f64::INFINITY), None);
    assert_eq!(dpi_to_u32(f64::from(u32::MAX) * 2.0), None);
}

#[test]
fn unit_codes_match_the_header() {
    // TWUN_* values, transcribed from twain.h. A wrong code silently selects the
    // wrong factor, so they are pinned as numbers, not as names.
    assert_eq!(TwUnit::Inches.code(), 0);
    assert_eq!(TwUnit::Centimeters.code(), 1);
    assert_eq!(TwUnit::Picas.code(), 2);
    assert_eq!(TwUnit::Points.code(), 3);
    assert_eq!(TwUnit::Twips.code(), 4);
    assert_eq!(TwUnit::Pixels.code(), 5);
    assert_eq!(TwUnit::Millimeters.code(), 6);
    assert_eq!(TwUnit::from_code(1), TwUnit::Centimeters);
    assert_eq!(TwUnit::from_code(7), TwUnit::Other(7));
}
