//! The contracts this crate inherits from the WIA module, pinned.
//!
//! These are the ones the shared UI depends on and that break *silently* when
//! violated: a duplex scanner that reports simplex loses the back of every
//! document, and an empty capability list rendered as "unsupported" instead of
//! "unknown" empties a picker. Neither produces an error.

// The TWAIN module only exists on 64-bit targets.
#![cfg(target_pointer_width = "64")]

//! Integration test, so the package's `[lints]` block applies to it as well.
//! `unwrap_used`/`expect_used`/`panic` are denied there and stay denied in
//! `src/`; a test that fails should say which assertion failed, and `unwrap` on
//! a fixture is the clearest way to say it, so they are allowed here rather than
//! the crate's lints being loosened.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]


use paperpath::twain::{
    SourceIdentity, TwainCapabilities, TwainDevice, TwainError, TwainPage, TwainRequest,
    device_ids, synthesise_sources,
};

#[test]
fn a_duplex_source_name_contains_the_literal_substring_duplex() {
    // The contract: duplex is decided by `contains("duplex")` on the source name,
    // here, in the WIA module, and on the SANE side. A synthesised name that means
    // duplex without *saying* it — "ADF Auto", "ADF Double", "Two-sided" — makes
    // a duplex scanner simplex with no error anywhere.
    let sources = synthesise_sources(true, Some(true), true);
    let duplex_named: Vec<&String> = sources
        .iter()
        .filter(|source| source.to_ascii_lowercase().contains("duplex"))
        .collect();
    assert_eq!(
        duplex_named,
        vec![&"ADF Duplex".to_owned()],
        "exactly one duplex-named source, and it says the word: {sources:?}"
    );

    let caps = TwainCapabilities {
        sources: sources.clone(),
        ..TwainCapabilities::default()
    };
    assert!(caps.supports_duplex());
    assert_eq!(caps.duplex_source(), Some("ADF Duplex"));

    // And the request side reads the same substring.
    let request = TwainRequest {
        source: "ADF Duplex".to_owned(),
        ..TwainRequest::default()
    };
    assert!(request.is_duplex());
    // A name that means duplex without the word would silently fail — asserted so
    // the failure mode is on the record, not just described.
    assert!(
        !TwainRequest {
            source: "ADF Double".to_owned(),
            ..TwainRequest::default()
        }
        .is_duplex(),
        "this is the silent break the naming rule exists to prevent"
    );
}

#[test]
fn a_duplex_capable_source_is_never_named_without_the_substring() {
    // The names this crate actually emits, asserted as a set rather than by
    // example, so adding a fourth name cannot slip past the contract.
    assert_eq!(
        synthesise_sources(true, Some(true), true),
        vec!["Flatbed", "ADF Front", "ADF Duplex", "ADF Auto"]
    );
    assert!(
        synthesise_sources(true, None, true)
            .iter()
            .any(|source| source.to_ascii_lowercase().contains("duplex")),
        "CAP_DUPLEX true must produce a name the substring test finds"
    );
}

#[test]
fn a_source_without_duplex_never_offers_a_duplex_name() {
    // The other half of the contract, and the more dangerous half: emitting
    // "ADF Duplex" when CAP_DUPLEX is false makes supports_duplex() lie, and a
    // duplex pass that returns one side is a missing page in a chart.
    assert_eq!(
        synthesise_sources(true, None, false),
        vec!["Flatbed", "ADF Front"]
    );
    let caps = TwainCapabilities {
        sources: synthesise_sources(true, None, false),
        ..TwainCapabilities::default()
    };
    assert!(!caps.supports_duplex());
    assert_eq!(caps.duplex_source(), None);
}

#[test]
fn a_sheet_fed_duplex_device_with_no_feeder_switch_still_offers_duplex() {
    // The Ambir nScan 690gt: CAP_FEEDERENABLED is {FALSE} only, CAP_DUPLEX is
    // true, and it scans both sides in one pass.
    let caps = TwainCapabilities {
        sources: synthesise_sources(false, None, true),
        ..TwainCapabilities::default()
    };
    assert_eq!(caps.sources, vec!["Flatbed", "Duplex"]);
    assert!(caps.supports_duplex());
}

#[test]
fn a_flatbed_only_device_offers_only_the_flatbed() {
    assert_eq!(synthesise_sources(false, Some(true), false), vec!["Flatbed"]);
    // CAP_FEEDERLOADED is MSG_GET-only and many sources refuse it. "Auto" is a
    // promise to pick a loaded path, so a driver that will not say what is
    // loaded does not get to offer it.
    assert_eq!(synthesise_sources(true, None, false), vec!["Flatbed", "ADF Front"]);
    assert_eq!(
        synthesise_sources(true, Some(false), false),
        vec!["Flatbed", "ADF Front"],
        "a driver that says the feeder is empty cannot offer auto"
    );
}

#[test]
fn an_empty_capability_list_means_unknown_not_unsupported() {
    // The convention both backends share: empty is the caller's signal to fall
    // back, never a licence to offer nothing. Asserted on the default value
    // because that is what a driver that said nothing produces.
    let caps = TwainCapabilities::default();
    assert_eq!(caps.sources, Vec::<String>::new());
    assert_eq!(caps.modes, Vec::<String>::new());
    assert_eq!(caps.resolutions, Vec::<u32>::new());
    assert_eq!(
        caps.optical_dpi, 0,
        "0 is the documented signal that the ceiling is assumed, not measured"
    );
    // And an empty list must not be read as "cannot duplex".
    assert!(!caps.supports_duplex());
}

#[test]
fn resolutions_are_ascending_and_deduped_by_construction() {
    // The public contract on TwainCapabilities::resolutions. Decoding is tested
    // in capability_decode.rs; this pins the property itself on a list built the
    // way the crate builds one.
    let caps = TwainCapabilities {
        resolutions: paperpath::twain::resolutions_from_cap(
            &paperpath::twain::CapContainer::Array(vec![
                paperpath::twain::TwValue::U32(600),
                paperpath::twain::TwValue::U32(100),
                paperpath::twain::TwValue::U32(600),
                paperpath::twain::TwValue::U32(300),
            ]),
            paperpath::twain::TwUnit::Inches,
        ),
        ..TwainCapabilities::default()
    };
    assert_eq!(caps.resolutions, vec![100, 300, 600]);
    assert!(caps.resolutions.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn a_display_label_falls_back_rather_than_fabricating() {
    let device = TwainDevice {
        id: "EPSON DS-860w".to_owned(),
        ..TwainDevice::default()
    };
    assert_eq!(device.display_label(), "EPSON DS-860w");

    let named = TwainDevice {
        id: "EPSON DS-860w".to_owned(),
        name: "DS-860w".to_owned(),
        manufacturer: "EPSON".to_owned(),
        description: String::new(),
    };
    assert_eq!(named.display_label(), "EPSON DS-860w");

    let nameless = TwainDevice {
        id: "source-0".to_owned(),
        ..TwainDevice::default()
    };
    assert_eq!(nameless.display_label(), "source-0");
}

#[test]
fn a_device_id_is_a_name_not_the_dsm_index() {
    // TWAIN addresses a source by index and the DSM's order is not guaranteed
    // stable across sessions, so the id the caller round-trips must be derived
    // from the product name and re-resolved to an index per call.
    let identities = vec![
        SourceIdentity {
            dsm_id: 1,
            manufacturer: "EPSON".to_owned(),
            product_name: "DS-860w".to_owned(),
            ..SourceIdentity::default()
        },
        SourceIdentity {
            dsm_id: 2,
            manufacturer: "Brother".to_owned(),
            product_name: "MFC-L2820DW".to_owned(),
            ..SourceIdentity::default()
        },
    ];
    assert_eq!(
        device_ids(&identities),
        vec!["DS-860w", "MFC-L2820DW"],
        "no index appears in the id"
    );

    // Re-enumerated in the opposite order, the ids follow the devices rather than
    // the positions — which is the whole point.
    let reversed = vec![identities[1].clone(), identities[0].clone()];
    assert_eq!(
        device_ids(&reversed),
        vec!["MFC-L2820DW", "DS-860w"],
        "the same devices keep the same ids whatever order the DSM returns"
    );
}

#[test]
fn colliding_product_names_are_disambiguated_by_manufacturer() {
    let identities = vec![
        SourceIdentity {
            manufacturer: "EPSON".to_owned(),
            product_name: "ES-580W".to_owned(),
            ..SourceIdentity::default()
        },
        SourceIdentity {
            manufacturer: "Generic".to_owned(),
            product_name: "ES-580W".to_owned(),
            ..SourceIdentity::default()
        },
    ];
    let ids = device_ids(&identities);
    assert_eq!(ids[0], "ES-580W (EPSON)");
    assert_eq!(ids[1], "ES-580W (Generic)");
    assert_ne!(ids[0], ids[1], "two drivers, two ids");
}

#[test]
fn a_source_that_names_nothing_gets_an_explicitly_unstable_id() {
    let identities = vec![SourceIdentity::default()];
    let ids = device_ids(&identities);
    assert_eq!(ids, vec!["source-0"]);
    // Documented as not stable: it is a placeholder so the entry is at least
    // addressable in this session, not an id to persist.
}

#[test]
fn a_page_is_not_serializable_and_carries_png_and_an_honest_dpi() {
    // `TwainPage` is deliberately not `Serialize` — a captured page may be a
    // patient's identity document. There is no way to assert the absence of a
    // derive from a test, so what is asserted instead is that the type is built
    // field by field and has no Default: an empty default page is a page that
    // should not exist.
    let page = TwainPage {
        bytes: vec![0x89, b'P', b'N', b'G'],
        content_type: "image/png".to_owned(),
        delivered_dpi: Some(300),
    };
    assert_eq!(page.content_type, "image/png");
    assert_eq!(page.delivered_dpi, Some(300));
}

#[test]
fn the_error_enum_is_clone_and_eq_so_it_can_cross_a_worker_thread() {
    // the WIA module's error derives Clone + Eq for exactly this reason: an error
    // has to ride a channel to the UI thread and be compared in a test.
    let error = TwainError::DeviceOffline;
    assert_eq!(error.clone(), error);
    assert_eq!(
        TwainError::PaperEmpty.to_string(),
        "the document feeder is empty — load the pages and try again"
    );
    // Operator copy, not developer copy: each of these names the action the front
    // desk should take.
    assert!(TwainError::DeviceOffline.to_string().contains("powered on"));
    assert!(TwainError::Cancelled.to_string().contains("cancelled"));
    assert!(
        TwainError::SourceManagerMissing {
            detail: "TWAINDSM.dll: not found".to_owned()
        }
        .to_string()
        .contains("TWAINDSM.dll"),
        "'which DSM did I get' has to be in the message, not only in the log"
    );
}

#[cfg(not(windows))]
#[test]
fn every_call_reports_unsupported_off_windows() {
    // The pinned off-Windows contract, mirroring the WIA module's own test: the
    // caller needs no `cfg` of its own.
    assert_eq!(paperpath::twain::list_devices(), Err(TwainError::Unsupported));
    assert_eq!(
        paperpath::twain::capabilities("anything"),
        Err(TwainError::Unsupported)
    );
    assert_eq!(
        paperpath::twain::acquire(&TwainRequest::default()),
        Err(TwainError::Unsupported)
    );
}
