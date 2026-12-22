//! Parser for the AAMVA record encoded in a driver's license PDF417 barcode.
//!
//! Takes the **decoded payload** and yields the demographics someone would
//! otherwise retype: name, date of birth, address, license number. Reading
//! them off the card instead of a keyboard removes a transcription step that
//! silently produces wrong records.
//!
//! ## The delimiters must survive decoding
//!
//! AAMVA delimits its structure with control characters — `LF` (0x0A) between
//! data elements, `RS` (0x1E) between records, `CR` (0x0D) terminating a
//! segment. Barcode libraries commonly default to a *human readable
//! interpretation* text mode that strips exactly those characters, which
//! collapses the whole record onto one line and destroys every field boundary.
//! Measured against a real license: the payload decoded to 574 bytes with a
//! valid header, and a naive element count over the HRI text found **zero**
//! elements. So a caller must hand over a form that still has them. With `rxing`
//! that is the text result: it keeps them, and the byte result is always empty
//! for PDF417 (see [`super::barcode`]). The parser takes `&[u8]` so that either
//! would do.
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
//! and a 4-digit length. The `DL` subfile (`ID` on an identity card, `EN` on an
//! enhanced license) holds the demographics as `LF`-separated `AAA<value>`
//! elements.
//!
//! The stated length is not used. It is wrong on real cards, and it cannot be right for the text
//! form `rxing` hands over: a length counts the card's ISO 8859-1 bytes, and an accented letter is
//! two bytes once it is UTF-8. A subfile runs to its segment terminator instead (`subfile_body`).
//!
//! ## Character set
//!
//! The standard (AAMVA 2020, D.6) encodes the symbol in ISO 8859-1, whose bytes are the code
//! points of the same value. The payload may reach this parser as those bytes or, through `rxing`'s
//! text form, already as UTF-8, so a value is read as UTF-8 when it is valid UTF-8 and as
//! ISO 8859-1 otherwise.
//!
//! ## Advisory, never a direct write
//!
//! Everything here is **advisory**. A parsed field is a suggestion for a person
//! to confirm before it is used. Two consequences are visible in the code:
//!
//! * A missing or unparseable field is [`None`]. Nothing is inferred, defaulted, or approximated.
//! * An **ambiguous date is discarded**, not guessed. See [`parse_date`].
//! * The words `NONE` and `unavl`, which the standard (D.12.5) has issuers write where there is no
//!   data, read as [`None`].
//!
//! Nothing in this module logs a field value; the whole payload is personal data.

use std::{
    collections::BTreeMap,
    fmt,
};

use chrono::{
    Datelike as _,
    NaiveDate,
};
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
/// Length of a subfile type, e.g. `DL`.
const SUBFILE_TYPE_LEN: usize = 2;
/// The subfile types that hold a person's demographics: driver's license,
/// identity card and enhanced driver's license (AAMVA 2020, D.12.4).
const LICENSE_SUBFILES: [&str; 3] = ["DL", "ID", "EN"];
/// Words the standard (AAMVA 2020, D.12.5) has issuers encode where a mandatory
/// element has no data (`NONE`) or the data is not available (`unavl`).
const PLACEHOLDERS: [&str; 2] = ["NONE", "unavl"];
/// The earliest year a date on a card can credibly state. An older one is a
/// misread, not somebody's birth date.
const EARLIEST_YEAR: i32 = 1900;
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
    /// No `DL`, `ID` or `EN` subfile was found.
    #[error("the record contains no license or identity-card subfile")]
    NoLicenseSubfile,
}

/// Administrative sex as printed on the document.
///
/// This is the document's field, which an application may map to its own sex or gender field
/// (administrative gender). It is **not** gender identity, which this codebase
/// carries separately and which no identity document records.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DocumentSex {
    /// AAMVA `DBC` value `1`.
    Male,
    /// AAMVA `DBC` value `2`.
    Female,
    /// AAMVA `DBC` value `9` — the document declines to state.
    NotSpecified,
}

impl fmt::Debug for DocumentSex {
    /// Never the value: it was read off a person's license.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DocumentSex(<redacted>)")
    }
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
    /// Subfile type the demographics came from — `DL`, `ID` or `EN`.
    pub subfile_type: String,
    /// Every data element found, keyed by its three-character code.
    elements: BTreeMap<String, String>,
}

impl fmt::Debug for AamvaRecord {
    /// Which elements are present and how long each is, never a value: the
    /// record is a whole driver's license.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let element_lengths: BTreeMap<&str, usize> = self
            .elements
            .iter()
            .map(|(code, value)| (code.as_str(), value.chars().count()))
            .collect();
        f.debug_struct("AamvaRecord")
            .field("version", &self.version)
            .field("subfile_type", &self.subfile_type)
            .field("element_lengths", &element_lengths)
            .finish_non_exhaustive()
    }
}

impl AamvaRecord {
    /// Value of one element code, e.g. `DAQ`, trimmed.
    ///
    /// Empty values are reported as [`None`]: several issuers pad unused
    /// elements with spaces, and a blank string is not a value. So are the
    /// placeholders `NONE` and `unavl`, which say that there is no value and
    /// must not become a person's name.
    #[must_use]
    pub fn element(&self, code: &str) -> Option<&str> {
        self.elements
            .get(code)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .filter(|value| !PLACEHOLDERS.iter().any(|word| value.eq_ignore_ascii_case(word)))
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
    #[must_use]
    pub fn middle_name(&self) -> Option<&str> {
        self.element("DAD")
    }

    /// Name suffix (`DCU`), e.g. `JR`.
    #[must_use]
    pub fn name_suffix(&self) -> Option<&str> {
        self.element("DCU")
    }

    /// Whether the family name was cut short to fit the card (`DDE`).
    ///
    /// [`None`] when the card does not say, or says it does not know. That is
    /// not the same as a whole name, and must not be shown as one.
    #[must_use]
    pub fn family_name_truncated(&self) -> Option<bool> {
        self.truncation_flag("DDE")
    }

    /// Whether the first name was cut short (`DDF`). [`None`] as for
    /// [`Self::family_name_truncated`].
    #[must_use]
    pub fn given_name_truncated(&self) -> Option<bool> {
        self.truncation_flag("DDF")
    }

    /// Whether the middle name was cut short (`DDG`). [`None`] as for
    /// [`Self::family_name_truncated`].
    #[must_use]
    pub fn middle_name_truncated(&self) -> Option<bool> {
        self.truncation_flag("DDG")
    }

    /// Whether the card says that at least one of its names was cut short.
    ///
    /// `false` means only that no flag says so, not that the names are whole.
    #[must_use]
    pub fn any_name_truncated(&self) -> bool {
        [
            self.family_name_truncated(),
            self.given_name_truncated(),
            self.middle_name_truncated(),
        ]
        .contains(&Some(true))
    }

    /// Read a truncation flag: `T` truncated, `N` not. `U` (unknown) and
    /// anything else say nothing.
    fn truncation_flag(&self, code: &str) -> Option<bool> {
        match self.element(code)? {
            "T" | "t" => Some(true),
            "N" | "n" => Some(false),
            _ => None,
        }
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
    /// a trailing `0000` after five digits is stripped rather than presented
    /// as a ZIP+4. Anything else is returned as the card states it, except a
    /// code of nothing but zeros, which is filler throughout.
    #[must_use]
    pub fn postal_code(&self) -> Option<&str> {
        let raw = self.element("DAK")?;
        if raw.bytes().all(|byte| matches!(byte, b'0' | b'-')) {
            return None;
        }
        let zip = raw
            .strip_suffix("0000")
            .map(|base| base.strip_suffix('-').unwrap_or(base))
            .filter(|base| base.len() == 5 && base.bytes().all(|byte| byte.is_ascii_digit()));
        Some(zip.unwrap_or(raw))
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
    ///
    /// A date after today is a misread and yields [`None`]. "Today" is read
    /// from the system clock in UTC with a day's grace, so that a card is not
    /// refused for being read east of Greenwich in the small hours; use
    /// [`Self::date_of_birth_as_of`] to say what today is. Where there is no
    /// clock (`wasm32`), no date is refused for being in the future.
    #[must_use]
    pub fn date_of_birth(&self) -> Option<NaiveDate> {
        match today_with_grace() {
            Some(today) => self.date_of_birth_as_of(today),
            None => parse_date(self.element("DBB")?, self.country()),
        }
    }

    /// [`Self::date_of_birth`] with today's date given.
    #[must_use]
    pub fn date_of_birth_as_of(&self, today: NaiveDate) -> Option<NaiveDate> {
        parse_date(self.element("DBB")?, self.country()).filter(|date| *date <= today)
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

/// Tomorrow's date in UTC: the latest "today" anywhere on Earth is under a day
/// ahead of it. [`None`] where the platform has no clock.
fn today_with_grace() -> Option<NaiveDate> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        /// Days from 0001-01-01 (day 1) to 1970-01-01.
        const UNIX_EPOCH_DAY: i64 = 719_163;
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        let days = i64::try_from(seconds / 86_400).ok()?;
        NaiveDate::from_num_days_from_ce_opt(i32::try_from(days.checked_add(UNIX_EPOCH_DAY)?.checked_add(1)?).ok()?)
    }
    #[cfg(target_arch = "wasm32")]
    {
        None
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
///
/// A year before 1900 is a misread and also yields [`None`].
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

    let date = match (preferred, fallback) {
        // Both readings are valid and disagree: refuse rather than guess.
        (Some(first), Some(second)) if first != second => None,
        (Some(date), _) | (None, Some(date)) => Some(date),
        (None, None) => None,
    };
    date.filter(|date| date.year() >= EARLIEST_YEAR)
}

/// Read `len` ASCII digits at `offset` as a `usize`.
fn digits_at(payload: &[u8], offset: usize, len: usize) -> Option<usize> {
    let end = offset.checked_add(len)?;
    let slice = payload.get(offset..end)?;
    std::str::from_utf8(slice).ok()?.trim().parse().ok()
}

/// Decode one element value: UTF-8 when it is valid UTF-8, else ISO 8859-1, in
/// which every byte is the code point of the same value. Never fails, so an
/// accented name cannot be dropped for its encoding (see the module docs).
fn decode_value(bytes: &[u8]) -> String {
    std::str::from_utf8(bytes).map_or_else(|_| bytes.iter().copied().map(char::from).collect(), str::to_owned)
}

/// Split one subfile body, as [`subfile_body`] returns it, into its data
/// elements: `LF`-separated `AAA<value>`.
///
/// The first value stated for a code is kept. A body whose terminator was lost
/// can run into a second subfile, whose elements must not replace this one's.
fn parse_elements(body: &[u8]) -> BTreeMap<String, String> {
    let mut elements = BTreeMap::new();

    for chunk in body.split(|byte| *byte == ELEMENT_SEPARATOR) {
        // A carriage return left at the end of an element is not part of it.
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
        let Ok(code) = std::str::from_utf8(code) else {
            continue;
        };
        if !code.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            continue;
        }
        elements
            .entry(code.to_owned())
            .or_insert_with(|| decode_value(value).trim().to_owned());
    }

    elements
}

/// Find where a subfile's elements begin (just past its type marker),
/// preferring the designator's offset but falling back to a scan for the marker.
///
/// Issuer offset fields are known to be wrong on real cards — some count from
/// the wrong origin, some are stale after a re-encode. When the offset does not
/// land on the expected type marker, or cannot be read at all, searching for it
/// recovers the record rather than failing a scan the operator watched succeed.
///
/// `designator_end` is where the subfile's own designator ends. An offset
/// before it could land on the designator, which opens with the same marker.
fn locate_subfile(
    payload: &[u8],
    subfile_type: &str,
    offset: Option<usize>,
    designator_end: usize,
    search_from: usize,
) -> Option<usize> {
    let marker = subfile_type.as_bytes();

    if let Some(offset) = offset
        && offset >= designator_end
        && payload.get(offset..).is_some_and(|rest| rest.starts_with(marker))
    {
        return offset.checked_add(marker.len());
    }

    // Fallback: scan for the type marker, but only past the designator block.
    // Each designator *begins* with the same two-character subfile type, so a
    // scan from the start of the payload matches a designator rather than the
    // subfile and then parses its offset digits as a bogus data element.
    let region = payload.get(search_from..)?;
    let found = region.windows(marker.len()).position(|window| window == marker)?;
    search_from.checked_add(found)?.checked_add(marker.len())
}

/// The nearest subfile that begins after `start`, going by the designators
/// whose offset really lands on their own type marker.
fn next_subfile(payload: &[u8], designators_start: usize, entry_count: usize, start: usize) -> Option<usize> {
    (0..entry_count)
        .filter_map(|index| {
            let base = designators_start.checked_add(index.checked_mul(DESIGNATOR_LEN)?)?;
            let type_end = base.checked_add(SUBFILE_TYPE_LEN)?;
            let marker = payload.get(base..type_end)?;
            let offset = digits_at(payload, type_end, 4)?;
            (offset > start && payload.get(offset..)?.starts_with(marker)).then_some(offset)
        })
        .min()
}

/// The elements of the subfile whose first element is at `start`.
///
/// Ends at the segment terminator, or where the `next` subfile begins, or at
/// the end of the data, whichever comes first. The designator's stated length
/// is deliberately not consulted: a short one would cut off the last elements
/// without a trace (see the module docs).
///
/// A `CR` directly before an `LF` is read as a line ending, not as the
/// terminator: nothing separates elements once a subfile has ended.
fn subfile_body(payload: &[u8], start: usize, next: Option<usize>) -> Option<&[u8]> {
    let rest = payload.get(start..)?;
    let bounded = next
        .and_then(|next| next.checked_sub(start))
        .and_then(|limit| rest.get(..limit))
        .unwrap_or(rest);
    let end = bounded
        .iter()
        .enumerate()
        .position(|(index, byte)| {
            *byte == SEGMENT_TERMINATOR && bounded.get(index.saturating_add(1)) != Some(&ELEMENT_SEPARATOR)
        })
        .unwrap_or(bounded.len());
    bounded.get(..end)
}

/// Parse the raw PDF417 payload from a driver's license or identity card.
///
/// # Errors
/// [`AamvaError::TooShort`] or [`AamvaError::NotAamva`] when the bytes are not
/// an AAMVA record, [`AamvaError::MalformedHeader`] when the header's numeric
/// fields do not parse, and [`AamvaError::NoLicenseSubfile`] when no `DL`, `ID`
/// or `EN` subfile is present.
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
        let (Some(type_end), Some(designator_end)) =
            (base.checked_add(SUBFILE_TYPE_LEN), base.checked_add(DESIGNATOR_LEN))
        else {
            break;
        };
        let Some(subfile_type) = payload
            .get(base..type_end)
            .and_then(|slice| std::str::from_utf8(slice).ok())
        else {
            break;
        };
        if !LICENSE_SUBFILES.contains(&subfile_type) {
            continue;
        }

        let offset = digits_at(payload, type_end, 4);
        let Some(start) = locate_subfile(payload, subfile_type, offset, designator_end, body_region_start) else {
            continue;
        };
        let next = next_subfile(payload, designators_start, entry_count, start);
        let Some(body) = subfile_body(payload, start, next) else {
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

    /// Parse, or fail the test.
    fn parsed(payload: &[u8]) -> AamvaRecord {
        let Ok(record) = parse(payload) else {
            panic!("the synthetic payload must parse");
        };
        record
    }

    /// Overwrite bytes in place, e.g. a designator's digits.
    fn patch(payload: &mut [u8], at: usize, bytes: &[u8]) {
        payload[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// Where the first designator's type, offset and length digits sit, and
    /// where the body it points at begins.
    const TYPE_AT: usize = 21;
    const BODY_AT: usize = 31;
    const OFFSET_AT: usize = 23;
    const LENGTH_AT: usize = 27;

    /// A record with a `DL` subfile and a second one of type `second`.
    fn two_subfiles(dl: &str, second: &str, second_body: &str) -> Vec<u8> {
        let header = "@\n\u{1e}\rANSI 636000090002";
        let first_at = header.len() + 2 * DESIGNATOR_LEN;
        let second_at = first_at + dl.len();
        format!(
            "{header}DL{first_at:04}{:04}{second}{second_at:04}{:04}{dl}{second_body}",
            dl.len(),
            second_body.len()
        )
        .into_bytes()
    }

    #[test]
    fn an_enhanced_license_reads_like_any_other() {
        let mut enhanced = sample();
        patch(&mut enhanced, TYPE_AT, b"EN");
        patch(&mut enhanced, BODY_AT, b"EN");
        let mut misplaced = enhanced.clone();
        patch(&mut misplaced, OFFSET_AT, b"9999");
        for payload in [enhanced, misplaced] {
            let record = parsed(&payload);
            assert_eq!(record.subfile_type, "EN");
            assert_eq!(record.family_name(), Some("SAMPLE"));
            assert_eq!(record.document_number(), Some("T64235789"));
            assert_eq!(record.element_codes(), parsed(&sample()).element_codes());
        }

        // A type that holds no demographics is still refused.
        let mut other = sample();
        patch(&mut other, TYPE_AT, b"ZN");
        patch(&mut other, BODY_AT, b"ZN");
        assert_eq!(parse(&other), Err(AamvaError::NoLicenseSubfile));
    }

    #[test]
    fn a_truncation_flag_is_read_and_never_assumed() {
        for (stated, read) in [
            ("T", Some(true)),
            ("N", Some(false)),
            ("U", None),
            ("X", None),
            (" ", None),
        ] {
            let family = parsed(&synthetic(&[("DCS", "SAMPLE"), ("DDE", stated)], None));
            assert_eq!(family.family_name_truncated(), read, "{stated}");
            assert_eq!(family.given_name_truncated(), None, "only the family name was flagged");
            assert_eq!(family.any_name_truncated(), read == Some(true), "{stated}");

            let first = parsed(&synthetic(&[("DCS", "SAMPLE"), ("DDF", stated)], None));
            assert_eq!(first.given_name_truncated(), read, "{stated}");
            assert_eq!(first.any_name_truncated(), read == Some(true), "{stated}");

            let middle = parsed(&synthetic(&[("DCS", "SAMPLE"), ("DDG", stated)], None));
            assert_eq!(middle.middle_name_truncated(), read, "{stated}");
            assert_eq!(middle.any_name_truncated(), read == Some(true), "{stated}");
        }
        // One truncated name is enough, whatever the others say.
        let mixed = parsed(&synthetic(&[("DDE", "N"), ("DDF", "U"), ("DDG", "T")], None));
        assert!(mixed.any_name_truncated());
    }

    #[test]
    fn an_accented_name_reads_from_either_encoding() {
        // The card's own encoding: one ISO 8859-1 byte per letter.
        let mut latin = synthetic(&[("DCS", "L#VESQUE"), ("DAC", "ALEX")], None);
        for byte in &mut latin {
            if *byte == b'#' {
                *byte = 0xC9;
            }
        }
        let record = parsed(&latin);
        assert_eq!(record.family_name(), Some("L\u{c9}VESQUE"));
        assert_eq!(record.given_name(), Some("ALEX"));

        // And as `rxing`'s text form hands it over, already UTF-8.
        let utf8 = synthetic(&[("DCS", "L\u{c9}VESQUE"), ("DAC", "ALEX")], None);
        assert_eq!(parsed(&utf8).family_name(), Some("L\u{c9}VESQUE"));
    }

    #[test]
    fn a_short_stated_length_loses_no_element() {
        let whole = parsed(&sample());
        for length in [b"0000", b"0002", b"0010", b"0040"] {
            let mut payload = sample();
            patch(&mut payload, LENGTH_AT, length);
            let record = parsed(&payload);
            assert!(record == whole, "stated length {length:?}");
            assert_eq!(record.document_number(), Some("T64235789"));
            assert_eq!(record.country(), Some("USA"));
        }
    }

    #[test]
    fn an_overlong_or_unreadable_length_does_not_run_into_the_next_subfile() {
        let dl = "DLDCSSAMPLE\nDAQT64235789\n\r";
        for length in [b"9999", b"0060", b"00?0"] {
            let mut payload = two_subfiles(dl, "ZN", "ZNZNAONE\nZNBTWO\n\r");
            patch(&mut payload, LENGTH_AT, length);
            let record = parsed(&payload);
            assert_eq!(record.element_codes(), ["DAQ", "DCS"], "stated length {length:?}");
            assert_eq!(record.document_number(), Some("T64235789"));
        }
    }

    #[test]
    fn a_missing_terminator_ends_at_the_next_subfile() {
        // No separator either, so only the next designator says where the
        // country ends.
        let payload = two_subfiles("DLDCSSAMPLE\nDCGUSA", "ZN", "ZNZNAONE\nZNBTWO\n\r");
        let record = parsed(&payload);
        assert_eq!(record.country(), Some("USA"));
        assert_eq!(record.element_codes(), ["DCG", "DCS"]);
    }

    #[test]
    fn a_later_subfile_never_replaces_the_first_ones_values() {
        // The terminator is lost and so is the second designator's offset, so
        // the body runs on into the second subfile.
        let mut payload = two_subfiles("DLDCSSAMPLE\nDACALEX\n", "ID", "IDDAQX1\nDCSOTHER\n\r");
        patch(&mut payload, OFFSET_AT + DESIGNATOR_LEN, b"9999");
        let record = parsed(&payload);
        assert_eq!(record.family_name(), Some("SAMPLE"));
        assert_eq!(record.given_name(), Some("ALEX"));
    }

    #[test]
    fn carriage_returns_before_the_separator_do_not_end_the_subfile() {
        let record = parsed(&synthetic(&[("DCS", "SAMPLE\r"), ("DAC", "ALEX\r")], None));
        assert_eq!(record.family_name(), Some("SAMPLE"));
        assert_eq!(record.given_name(), Some("ALEX"));
    }

    #[test]
    fn an_offset_that_lands_on_the_designator_or_is_unreadable_is_not_believed() {
        // 21 is where the designator itself starts, and it opens with `DL` too.
        for offset in [b"0021", b"00?1"] {
            let mut payload = sample();
            patch(&mut payload, OFFSET_AT, offset);
            assert_eq!(parsed(&payload).family_name(), Some("SAMPLE"), "{offset:?}");
        }
    }

    #[test]
    fn the_standards_placeholders_read_as_absent() {
        let record = parsed(&synthetic(
            &[
                ("DCS", "SAMPLE"),
                ("DAC", "NONE"),
                ("DAD", "unavl"),
                ("DCU", "NONE"),
                ("DAH", "none"),
                ("DAI", "UNAVL"),
                ("DBB", "unavl"),
                ("DBC", "NONE"),
            ],
            None,
        ));
        assert_eq!(record.family_name(), Some("SAMPLE"));
        assert_eq!(record.given_name(), None);
        assert_eq!(record.middle_name(), None);
        assert_eq!(record.name_suffix(), None);
        assert_eq!(record.address_line2(), None);
        assert_eq!(record.city(), None);
        assert_eq!(record.date_of_birth(), None);
        assert!(record.sex().is_none());
    }

    #[test]
    fn an_unstated_field_is_never_given_a_value() {
        let record = parsed(&synthetic(&[("DCF", "X1")], None));
        for value in [
            record.family_name(),
            record.given_name(),
            record.middle_name(),
            record.name_suffix(),
            record.document_number(),
            record.address_line1(),
            record.address_line2(),
            record.city(),
            record.jurisdiction(),
            record.postal_code(),
            record.country(),
        ] {
            assert_eq!(value, None);
        }
        for flag in [
            record.family_name_truncated(),
            record.given_name_truncated(),
            record.middle_name_truncated(),
        ] {
            assert_eq!(flag, None);
        }
        assert!(record.sex().is_none());
        assert_eq!(record.date_of_birth(), None);
        assert_eq!(record.expiry_date(), None);
        assert_eq!(record.issue_date(), None);
    }

    #[test]
    fn only_zip_filler_is_stripped_from_a_postal_code() {
        for (stated, read) in [
            ("120010000", Some("12001")),
            ("12001-0000", Some("12001")),
            ("120011234", Some("120011234")),
            ("12001", Some("12001")),
            ("10000", Some("10000")),
            ("K1A 0B1", Some("K1A 0B1")),
            ("000000000", None),
        ] {
            let record = parsed(&synthetic(&[("DAK", stated)], None));
            assert_eq!(record.postal_code(), read, "{stated}");
        }
    }

    #[test]
    fn a_birth_date_in_the_future_is_refused() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 29).unwrap();
        for (stated, read) in [
            ("12292026", Some(today)),
            ("12302026", None),
            ("01312080", None),
            ("01311980", NaiveDate::from_ymd_opt(1980, 1, 31)),
        ] {
            let record = parsed(&synthetic(&[("DBB", stated)], Some("USA")));
            assert_eq!(record.date_of_birth_as_of(today), read, "{stated}");
        }
        // The public accessor asks the clock.
        let future = parsed(&synthetic(&[("DBB", "01319980")], Some("USA")));
        assert_eq!(future.date_of_birth(), None);
        // An expiry date is meant to be in the future.
        assert_eq!(
            parsed(&synthetic(&[("DBA", "01312080")], Some("USA"))).expiry_date(),
            NaiveDate::from_ymd_opt(2080, 1, 31)
        );
    }

    #[test]
    fn a_date_before_1900_is_refused() {
        assert_eq!(parse_date("01310001", Some("USA")), None);
        assert_eq!(parse_date("12311899", Some("USA")), None);
        assert_eq!(parse_date("01011900", Some("USA")), NaiveDate::from_ymd_opt(1900, 1, 1));
    }

    #[test]
    fn debug_prints_no_license_value() {
        let small = parsed(&synthetic(&[("DCS", "SAMPLE"), ("DBC", "2")], None));
        assert_eq!(
            format!("{small:?}"),
            r#"AamvaRecord { version: 9, subfile_type: "DL", element_lengths: {"DBC": 1, "DCS": 6}, .. }"#
        );

        let record = parsed(&sample());
        for text in [format!("{record:?}"), format!("{record:#?}")] {
            // The one-digit sex code is covered by the exact text above.
            for value in record.elements.values().filter(|value| value.len() > 1) {
                assert!(!text.contains(value.as_str()), "a value leaked");
            }
            assert!(!text.contains("636000"), "the issuer leaked");
        }
        assert_eq!(format!("{:?}", record.sex()), "Some(DocumentSex(<redacted>))");
    }

    #[test]
    fn a_damaged_payload_never_panics() {
        let read_everything = |payload: &[u8]| {
            if let Ok(record) = parse(payload) {
                let _debug = format!("{record:?}");
                let _text = (record.postal_code(), record.middle_name(), record.name_suffix());
                let _dates = (record.date_of_birth(), record.expiry_date(), record.issue_date());
                let _sex = record.sex();
            }
        };
        let whole = sample();
        for end in 0..=whole.len() {
            read_everything(&whole[..end]);
        }
        for at in 0..whole.len() {
            for byte in [0x00, 0x0A, 0x0D, b'9', 0xC9, 0xFF] {
                let mut damaged = whole.clone();
                damaged[at] = byte;
                read_everything(&damaged);
            }
        }
        // Not ASCII digits, but digits to a careless check.
        assert_eq!(parse_date("\u{661}\u{662}\u{663}\u{664}", None), None);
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
