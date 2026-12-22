//! Parser for the AAMVA record encoded in a driver's license PDF417 barcode.
//!
//! Takes the **raw decoded bytes** and yields the demographics someone would
//! otherwise retype: name, date of birth, address, license number. Reading
//! them off the card instead of a keyboard removes a transcription step that
//! silently produces wrong records.
//!
//! ## Raw bytes, never "human readable" text
//!
//! AAMVA delimits its structure with control characters — `LF` (0x0A) between
//! data elements, `RS` (0x1E) between records, `CR` (0x0D) terminating a
//! segment. Barcode libraries commonly default to a *human readable
//! interpretation* text mode that strips exactly those characters, which
//! collapses the whole record onto one line and destroys every field boundary.
//! Measured against a real license: the payload decoded to 574 bytes with a
//! valid header, and a naive element count over the HRI text found **zero**
//! elements. So this parser takes `&[u8]`, and callers must hand it the raw
//! payload — in `rxing`, the byte result rather than the text result.
//!
//! ## Layout
//!
//! ```text
//! @ LF RS CR  ANSI  636000  09  00  02   <designators>   <subfiles>
//! ^  ^  ^  ^  ^     ^       ^   ^   ^
//! |  |  |  |  |     IIN     |   |   entry count
//! |  |  |  |  file type     |   jurisdiction version
//! |  |  |  segment terminator   AAMVA version
//! |  |  record separator
//! |  element separator
//! compliance indicator
//! ```
//!
//! Each 10-byte designator is a 2-character subfile type plus a 4-digit offset
//! and a 4-digit length. The `DL` (or `ID`) subfile holds the demographics as
//! `LF`-separated `AAA<value>` elements.
//!
//! ## Advisory, never a direct write
//!
//! A parsed field is a suggestion for a person to confirm before it is used.
//! Two consequences are visible in the code:
//!
//! * A missing or unparseable field is [`None`]. Nothing is inferred, defaulted, or approximated.
//! * An **ambiguous date is discarded**, not guessed. See [`parse_date`].
//!
//! Nothing in this module logs a field value; the whole payload is personal data.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use thiserror::Error;

/// Compliance indicator: the first byte of every AAMVA payload.
const COMPLIANCE_INDICATOR: u8 = b'@';
/// Data element separator (`LF`).
const ELEMENT_SEPARATOR: u8 = 0x0A;
/// Segment terminator (`CR`).
const SEGMENT_TERMINATOR: u8 = 0x0D;
/// File type marker following the four header control characters.
const FILE_TYPE: &[u8] = b"ANSI ";
/// Length of one subfile designator: type (2) + offset (4) + length (4).
const DESIGNATOR_LEN: usize = 10;
/// Length of a data element's code prefix.
const CODE_LEN: usize = 3;

/// Why a payload could not be read as an AAMVA record.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum AamvaError {
    /// The payload is too short to contain a header.
    #[error("the barcode payload is too short to be an AAMVA record")]
    TooShort,
    /// The compliance indicator or file type marker is wrong.
    ///
    /// Usually means the decoded symbol was not a driver's license at all — a
    /// shipping label or a loyalty card, for instance.
    #[error("this barcode is not an AAMVA driver's license record")]
    NotAamva,
    /// The header was present but its numeric fields did not parse.
    #[error("the AAMVA header is malformed")]
    MalformedHeader,
    /// No `DL` or `ID` subfile was found.
    #[error("the record contains no license or identity-card subfile")]
    NoLicenseSubfile,
}

/// Administrative sex as printed on the document.
///
/// This is the document's field, which an application may map to its own sex or gender field
/// (administrative gender). It is **not** gender identity, which this codebase
/// carries separately and which no identity document records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentSex {
    /// AAMVA `DBC` value `1`.
    Male,
    /// AAMVA `DBC` value `2`.
    Female,
    /// AAMVA `DBC` value `9` — the document declines to state.
    NotSpecified,
}

/// A parsed AAMVA record.
///
/// Field accessors return [`None`] rather than an empty string when the card
/// omits an element, so a caller cannot mistake "absent" for "blank".
#[derive(Clone, PartialEq, Eq)]
pub struct AamvaRecord {
    /// Issuer Identification Number, identifying the issuing jurisdiction.
    pub issuer_id: String,
    /// AAMVA version the card was encoded against.
    pub version: u8,
    /// Subfile type the demographics came from — `DL` or `ID`.
    pub subfile_type: String,
    /// Every data element found, keyed by its three-character code.
    elements: BTreeMap<String, String>,
}

// Written by hand so that `{:?}` can never print a person's name, birth date,
// address or license number: only where the card is from and how much it held.
impl std::fmt::Debug for AamvaRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AamvaRecord")
            .field("issuer_id", &self.issuer_id)
            .field("version", &self.version)
            .field("subfile_type", &self.subfile_type)
            .field("elements", &format_args!("<{} elements>", self.elements.len()))
            .finish()
    }
}

impl AamvaRecord {
    /// Raw value of one element code, e.g. `DAQ`.
    ///
    /// Empty values are reported as [`None`]: several issuers pad unused
    /// elements with spaces, and a blank string is not a value.
    #[must_use]
    pub fn element(&self, code: &str) -> Option<&str> {
        self.elements
            .get(code)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    }

    /// Every element code present, for diagnostics.
    ///
    /// Codes only — never values, which are personal data.
    #[must_use]
    pub fn element_codes(&self) -> Vec<&str> {
        self.elements.keys().map(String::as_str).collect()
    }

    /// How many elements the record carries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.elements.len()
    }

    /// Whether the record carried no elements at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }

    /// Family name (`DCS`).
    #[must_use]
    pub fn family_name(&self) -> Option<&str> {
        self.element("DCS")
    }

    /// Given name (`DAC`).
    #[must_use]
    pub fn given_name(&self) -> Option<&str> {
        self.element("DAC")
    }

    /// Middle name or names (`DAD`).
    ///
    /// `NONE` is a real value issuers write when the holder has no middle name,
    /// and it must not become a person's middle name.
    #[must_use]
    pub fn middle_name(&self) -> Option<&str> {
        self.element("DAD").filter(|value| !value.eq_ignore_ascii_case("NONE"))
    }

    /// Name suffix (`DCU`), e.g. `JR`.
    #[must_use]
    pub fn name_suffix(&self) -> Option<&str> {
        self.element("DCU").filter(|value| !value.eq_ignore_ascii_case("NONE"))
    }

    /// License or identity-card number (`DAQ`).
    #[must_use]
    pub fn document_number(&self) -> Option<&str> {
        self.element("DAQ")
    }

    /// Street address, first line (`DAG`).
    #[must_use]
    pub fn address_line1(&self) -> Option<&str> {
        self.element("DAG")
    }

    /// Street address, second line (`DAH`).
    #[must_use]
    pub fn address_line2(&self) -> Option<&str> {
        self.element("DAH")
    }

    /// City (`DAI`).
    #[must_use]
    pub fn city(&self) -> Option<&str> {
        self.element("DAI")
    }

    /// Jurisdiction / state code (`DAJ`).
    #[must_use]
    pub fn jurisdiction(&self) -> Option<&str> {
        self.element("DAJ")
    }

    /// Postal code (`DAK`).
    ///
    /// Issuers zero-pad this to nine characters even for a five-digit ZIP, so
    /// a trailing `0000` is stripped rather than presented as a ZIP+4.
    #[must_use]
    pub fn postal_code(&self) -> Option<&str> {
        let raw = self.element("DAK")?;
        raw.strip_suffix("0000")
            .map_or(Some(raw), |base| if base.is_empty() { Some(raw) } else { Some(base) })
    }

    /// Issuing country (`DCG`), e.g. `USA` or `CAN`.
    #[must_use]
    pub fn country(&self) -> Option<&str> {
        self.element("DCG")
    }

    /// Administrative sex as printed (`DBC`).
    ///
    /// An unrecognised value yields [`None`] rather than a default: guessing a
    /// person's recorded sex is exactly the kind of fabrication this code
    /// refuses elsewhere.
    #[must_use]
    pub fn sex(&self) -> Option<DocumentSex> {
        match self.element("DBC")? {
            "1" => Some(DocumentSex::Male),
            "2" => Some(DocumentSex::Female),
            "9" => Some(DocumentSex::NotSpecified),
            _ => None,
        }
    }

    /// Date of birth (`DBB`).
    #[must_use]
    pub fn date_of_birth(&self) -> Option<NaiveDate> {
        parse_date(self.element("DBB")?, self.country())
    }

    /// Document expiry date (`DBA`).
    #[must_use]
    pub fn expiry_date(&self) -> Option<NaiveDate> {
        parse_date(self.element("DBA")?, self.country())
    }

    /// Document issue date (`DBD`).
    #[must_use]
    pub fn issue_date(&self) -> Option<NaiveDate> {
        parse_date(self.element("DBD")?, self.country())
    }
}

/// Parse an eight-digit AAMVA date.
///
/// The standard specifies `MMDDCCYY` for the United States and `CCYYMMDD` for
/// Canada, distinguished by the `DCG` country element — which plenty of cards
/// omit. So the indicated ordering is tried first and the other is a fallback.
///
/// **If both orderings yield a valid but different date, the result is
/// [`None`].** A date of birth is identity-critical, and silently picking one
/// of two defensible readings is worse than declining to read it — the operator
/// can see the card.
#[must_use]
pub fn parse_date(raw: &str, country: Option<&str>) -> Option<NaiveDate> {
    let digits = raw.trim();
    if digits.len() != 8 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }

    let month_day_year = NaiveDate::parse_from_str(digits, "%m%d%Y").ok();
    let year_month_day = NaiveDate::parse_from_str(digits, "%Y%m%d").ok();

    let canadian = country.is_some_and(|code| code.eq_ignore_ascii_case("CAN"));
    let (preferred, fallback) = if canadian {
        (year_month_day, month_day_year)
    } else {
        (month_day_year, year_month_day)
    };

    match (preferred, fallback) {
        // Both readings are valid and disagree: refuse rather than guess.
        (Some(first), Some(second)) if first != second => None,
        (Some(date), _) | (None, Some(date)) => Some(date),
        (None, None) => None,
    }
}

/// Read `len` ASCII digits at `offset` as a `usize`.
fn digits_at(payload: &[u8], offset: usize, len: usize) -> Option<usize> {
    let end = offset.checked_add(len)?;
    let slice = payload.get(offset..end)?;
    std::str::from_utf8(slice).ok()?.trim().parse().ok()
}

/// Split one subfile body into its data elements.
///
/// The body opens with a repeat of the two-character subfile type, then
/// `LF`-separated `AAA<value>` elements, ending at the segment terminator.
fn parse_elements(body: &[u8]) -> BTreeMap<String, String> {
    let mut elements = BTreeMap::new();

    for chunk in body.split(|byte| *byte == ELEMENT_SEPARATOR) {
        // Trim the segment terminator and any stray whitespace padding.
        let chunk: &[u8] = match chunk.split(|byte| *byte == SEGMENT_TERMINATOR).next() {
            Some(head) => head,
            None => continue,
        };
        if chunk.len() <= CODE_LEN {
            continue;
        }
        let (Some(code), Some(value)) = (chunk.get(..CODE_LEN), chunk.get(CODE_LEN..)) else {
            continue;
        };
        let (Ok(code), Ok(value)) = (std::str::from_utf8(code), std::str::from_utf8(value)) else {
            continue;
        };
        if !code.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            continue;
        }
        elements.insert(code.to_owned(), value.trim().to_owned());
    }

    elements
}

/// Locate a subfile body, preferring the designator's offset but falling back
/// to a scan for the type marker.
///
/// Issuer offset fields are known to be wrong on real cards — some count from
/// the wrong origin, some are stale after a re-encode. When the offset does not
/// land on the expected type marker, searching for it recovers the record
/// rather than failing a scan the operator watched succeed.
fn locate_subfile<'a>(
    payload: &'a [u8],
    subfile_type: &str,
    offset: usize,
    length: usize,
    search_from: usize,
) -> Option<&'a [u8]> {
    let marker = subfile_type.as_bytes();

    if let Some(end) = offset.checked_add(length)
        && let Some(slice) = payload.get(offset..end.min(payload.len()))
        && slice.starts_with(marker)
    {
        return slice.get(marker.len()..);
    }

    // Fallback: scan for the type marker, but only past the designator block.
    // Each designator *begins* with the same two-character subfile type, so a
    // scan from the start of the payload matches a designator rather than the
    // subfile and then parses its offset digits as a bogus data element.
    let region = payload.get(search_from..)?;
    let start = region.windows(marker.len()).position(|window| window == marker)?;
    let body_start = start.checked_add(marker.len())?;
    region.get(body_start..)
}

/// Parse the raw PDF417 payload from a driver's license or identity card.
///
/// # Errors
/// [`AamvaError::TooShort`] or [`AamvaError::NotAamva`] when the bytes are not
/// an AAMVA record, [`AamvaError::MalformedHeader`] when the header's numeric
/// fields do not parse, and [`AamvaError::NoLicenseSubfile`] when no `DL` or
/// `ID` subfile is present.
pub fn parse(payload: &[u8]) -> Result<AamvaRecord, AamvaError> {
    // Header is 21 bytes for version >= 2; refuse anything that cannot hold one
    // designator beyond it.
    if payload.len() < 31 {
        return Err(AamvaError::TooShort);
    }
    if payload.first() != Some(&COMPLIANCE_INDICATOR) {
        return Err(AamvaError::NotAamva);
    }
    if payload.get(4..9) != Some(FILE_TYPE) {
        return Err(AamvaError::NotAamva);
    }

    let issuer_id = payload
        .get(9..15)
        .and_then(|slice| std::str::from_utf8(slice).ok())
        .ok_or(AamvaError::MalformedHeader)?
        .to_owned();

    let version = u8::try_from(digits_at(payload, 15, 2).ok_or(AamvaError::MalformedHeader)?)
        .map_err(|_| AamvaError::MalformedHeader)?;

    // Version 2 introduced the jurisdiction-version field, shifting everything
    // after it by two bytes.
    let entries_offset = if version >= 2 { 19 } else { 17 };
    let entry_count = digits_at(payload, entries_offset, 2).ok_or(AamvaError::MalformedHeader)?;
    let designators_start = entries_offset.checked_add(2).ok_or(AamvaError::MalformedHeader)?;

    // Subfile bodies begin after the designator block; the fallback scan must
    // not look before this or it matches a designator's own type marker.
    let body_region_start = entry_count
        .checked_mul(DESIGNATOR_LEN)
        .and_then(|block| designators_start.checked_add(block))
        .unwrap_or(designators_start);

    for index in 0..entry_count {
        let Some(base) = index
            .checked_mul(DESIGNATOR_LEN)
            .and_then(|shift| designators_start.checked_add(shift))
        else {
            break;
        };
        let Some(type_end) = base.checked_add(2) else {
            break;
        };
        let Some(subfile_type) = payload
            .get(base..type_end)
            .and_then(|slice| std::str::from_utf8(slice).ok())
        else {
            break;
        };
        if subfile_type != "DL" && subfile_type != "ID" {
            continue;
        }

        let Some(offset) = digits_at(payload, type_end, 4) else {
            continue;
        };
        let Some(length) = digits_at(payload, type_end.saturating_add(4), 4) else {
            continue;
        };

        let Some(body) = locate_subfile(payload, subfile_type, offset, length, body_region_start) else {
            continue;
        };
        let elements = parse_elements(body);
        if elements.is_empty() {
            continue;
        }

        return Ok(AamvaRecord {
            issuer_id,
            version,
            subfile_type: subfile_type.to_owned(),
            elements,
        });
    }

    Err(AamvaError::NoLicenseSubfile)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a synthetic AAMVA payload. Entirely invented data — no real
    /// license content appears anywhere in this file.
    fn synthetic(elements: &[(&str, &str)], country: Option<&str>) -> Vec<u8> {
        let mut body = String::from("DL");
        for (code, value) in elements {
            body.push_str(code);
            body.push_str(value);
            body.push('\n');
        }
        if let Some(country) = country {
            body.push_str("DCG");
            body.push_str(country);
            body.push('\n');
        }
        body.push('\r');

        // 21-byte v9 header, then one designator.
        // Exactly 21 bytes: @ LF RS CR | "ANSI " | IIN(6) | version(2) |
        // jurisdiction version(2) | entry count(2). The length matters — the
        // designator must land exactly where `parse` looks for it.
        let header = "@\n\u{1e}\rANSI 636000090001";
        let offset = header.len().saturating_add(DESIGNATOR_LEN);
        let designator = format!("DL{offset:04}{:04}", body.len());

        let mut payload = String::with_capacity(offset.saturating_add(body.len()));
        payload.push_str(header);
        payload.push_str(&designator);
        payload.push_str(&body);
        payload.into_bytes()
    }

    fn sample() -> Vec<u8> {
        synthetic(
            &[
                ("DCS", "SAMPLE"),
                ("DAC", "ALEX"),
                ("DAD", "RIVER"),
                ("DBB", "01311980"),
                ("DBA", "08242029"),
                ("DBD", "08242021"),
                ("DBC", "2"),
                ("DAG", "100 EXAMPLE ST"),
                ("DAI", "SPRINGFIELD"),
                ("DAJ", "NY"),
                ("DAK", "120010000"),
                ("DAQ", "T64235789"),
            ],
            Some("USA"),
        )
    }

    #[test]
    fn parses_a_complete_record() {
        let Ok(record) = parse(&sample()) else {
            panic!("the synthetic payload must parse");
        };
        assert_eq!(record.issuer_id, "636000");
        assert_eq!(record.version, 9);
        assert_eq!(record.subfile_type, "DL");
        assert_eq!(record.family_name(), Some("SAMPLE"));
        assert_eq!(record.given_name(), Some("ALEX"));
        assert_eq!(record.document_number(), Some("T64235789"));
        assert_eq!(record.jurisdiction(), Some("NY"));
    }

    #[test]
    fn reads_us_dates_as_month_day_year() {
        let Ok(record) = parse(&sample()) else {
            panic!("the synthetic payload must parse");
        };
        assert_eq!(
            record.date_of_birth(),
            NaiveDate::from_ymd_opt(1980, 1, 31),
            "01311980 is 31 January 1980, not an invalid month 13"
        );
        assert_eq!(record.expiry_date(), NaiveDate::from_ymd_opt(2029, 8, 24));
    }

    #[test]
    fn reads_canadian_dates_as_year_month_day() {
        let payload = synthetic(&[("DCS", "SAMPLE"), ("DBB", "19800131")], Some("CAN"));
        let Ok(record) = parse(&payload) else {
            panic!("the synthetic payload must parse");
        };
        assert_eq!(record.date_of_birth(), NaiveDate::from_ymd_opt(1980, 1, 31));
    }

    #[test]
    fn an_ambiguous_date_is_refused_rather_than_guessed() {
        // 01021003 reads as 2 January 1003 (MMDDCCYY) or 1003-02-10 (CCYYMMDD).
        // Both are valid dates and they disagree, so neither is trustworthy.
        assert_eq!(parse_date("01021003", Some("USA")), None);
    }

    #[test]
    fn an_unambiguous_date_still_parses_without_a_country_hint() {
        // Month 20 is impossible, so only CCYYMMDD can be meant.
        assert_eq!(parse_date("20250115", None), NaiveDate::from_ymd_opt(2025, 1, 15));
    }

    #[test]
    fn rejects_dates_that_are_not_eight_digits() {
        assert_eq!(parse_date("0131198", Some("USA")), None);
        assert_eq!(parse_date("01/31/80", Some("USA")), None);
        assert_eq!(parse_date("", None), None);
    }

    #[test]
    fn none_middle_name_is_not_treated_as_a_name() {
        let payload = synthetic(&[("DCS", "SAMPLE"), ("DAD", "NONE")], Some("USA"));
        let Ok(record) = parse(&payload) else {
            panic!("the synthetic payload must parse");
        };
        assert_eq!(record.middle_name(), None);
        assert_eq!(record.family_name(), Some("SAMPLE"));
    }

    #[test]
    fn a_padded_postal_code_loses_its_filler() {
        let Ok(record) = parse(&sample()) else {
            panic!("the synthetic payload must parse");
        };
        assert_eq!(record.postal_code(), Some("12001"));
    }

    #[test]
    fn administrative_sex_maps_only_known_values() {
        let payload = synthetic(&[("DCS", "S"), ("DBC", "2")], None);
        let Ok(record) = parse(&payload) else {
            panic!("the synthetic payload must parse");
        };
        assert_eq!(record.sex(), Some(DocumentSex::Female));

        let odd = synthetic(&[("DCS", "S"), ("DBC", "X")], None);
        let Ok(record) = parse(&odd) else {
            panic!("the synthetic payload must parse");
        };
        assert_eq!(record.sex(), None, "an unknown code is never defaulted");
    }

    #[test]
    fn a_blank_element_reads_as_absent_not_as_empty() {
        let payload = synthetic(&[("DCS", "SAMPLE"), ("DAH", "   ")], None);
        let Ok(record) = parse(&payload) else {
            panic!("the synthetic payload must parse");
        };
        assert_eq!(record.address_line2(), None);
    }

    #[test]
    fn a_wrong_offset_still_finds_the_subfile() {
        // Real cards ship bad offsets; the fallback scan is what rescues them.
        let mut payload = sample();
        // Corrupt the designator's offset digits in place.
        for (index, byte) in b"9999".iter().enumerate() {
            if let Some(slot) = payload.get_mut(23_usize.saturating_add(index)) {
                *slot = *byte;
            }
        }
        let Ok(record) = parse(&payload) else {
            panic!("the fallback scan should recover the subfile");
        };
        assert_eq!(record.family_name(), Some("SAMPLE"));
    }

    #[test]
    fn a_non_license_barcode_is_rejected_clearly() {
        assert_eq!(
            parse(b"not a license at all, just some text here ok"),
            Err(AamvaError::NotAamva)
        );
    }

    #[test]
    fn a_short_payload_is_rejected_before_indexing() {
        assert_eq!(parse(b"@\n\x1e\rANSI"), Err(AamvaError::TooShort));
    }

    #[test]
    fn element_codes_are_exposed_but_values_are_not() {
        let Ok(record) = parse(&sample()) else {
            panic!("the synthetic payload must parse");
        };
        let codes = record.element_codes();
        assert!(codes.contains(&"DAQ"));
        assert!(codes.contains(&"DBB"));
        // The diagnostic surface is codes only — values are personal data.
        assert!(codes.iter().all(|code| code.len() == CODE_LEN));
        assert!(record.len() >= 12);
        assert!(!record.is_empty());
    }
}
