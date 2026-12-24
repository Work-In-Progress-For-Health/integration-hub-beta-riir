//! Shared field conversions.
//!
//! Implements `spec/16-proms-transformer.md` §6.1.
//!
//! # Dates carry no timezone and UTC is assumed
//!
//! §6.1.2 and §9.3. WPAS supplies no offset, so every parsed value is
//! stamped UTC. If WPAS means Europe/London, an appointment time is up to
//! an hour early for seven months of the year — and in the direction that
//! makes it look earlier than it is. The Python's own comment says
//! "confirm with the spec owner"; that confirmation does not appear to
//! have happened.

use time::{Date, Duration, Month, OffsetDateTime, Time, UtcOffset};

/// Title prefixes seen in the WPAS consultant name field (§6.1.3).
const NAME_PREFIXES: [&str; 14] = [
    "DR",
    "DR.",
    "MR",
    "MR.",
    "MRS",
    "MRS.",
    "MS",
    "MS.",
    "MISS",
    "PROF",
    "PROF.",
    "PROFESSOR",
    "SIR",
    "DAME",
];

/// A WPAS date, with the time and offset when it carried them (§6.1.1a).
struct Moment {
    /// The date as written, before any offset is applied.
    date: Date,
    /// Midnight when only a date was supplied (§6.1.2).
    clock: Time,
    /// UTC when none was supplied (§6.1.2 and §9.3).
    offset: UtcOffset,
}

impl Moment {
    /// Read any form §6.1.1a lists.
    ///
    /// By hand rather than with a list of format descriptions, because the
    /// forms multiply (four dates by six times by four offsets) and the first
    /// version's list of seven left out ones the Python had been reading.
    fn read(raw: &str) -> Option<Self> {
        let value = raw.trim();

        // `YYYYMMDDHHMMSS`: all fourteen or nothing. The Python reads twelve
        // digits as 09:01:05 where the sender meant 09:15 (§6.1.1b).
        if value.len() == 14 && all_digits(value) {
            return Some(Self {
                date: read_date(value.get(..8)?)?,
                clock: read_clock(value.get(8..)?)?,
                offset: UtcOffset::UTC,
            });
        }

        let Some((date, rest)) =
            value.split_once(|c: char| matches!(c, 'T' | 't') || c.is_whitespace())
        else {
            return Some(Self {
                date: read_date(value)?,
                clock: Time::MIDNIGHT,
                offset: UtcOffset::UTC,
            });
        };
        let rest = rest.trim_start();
        let (clock, offset) = if let Some(clock) = rest.strip_suffix('Z') {
            (clock, UtcOffset::UTC)
        } else if let Some((clock, ahead)) = rest.split_once('+') {
            (clock, read_offset(ahead)?)
        } else if let Some((clock, behind)) = rest.split_once('-') {
            let seconds = read_offset(behind)?.whole_seconds().checked_neg()?;
            (clock, UtcOffset::from_whole_seconds(seconds).ok()?)
        } else {
            (rest, UtcOffset::UTC)
        };

        Some(Self {
            date: read_date(date)?,
            // `09:30 +01:00`: a space before the offset is allowed.
            clock: read_clock(clock.trim_end())?,
            offset,
        })
    }
}

/// Whether every character is an ASCII digit, and there is at least one.
fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// One or two digits: a day, a month, an hour, a minute or a second.
fn short_number(text: &str) -> Option<u8> {
    (text.len() <= 2 && all_digits(text))
        .then(|| text.parse().ok())
        .flatten()
}

/// The date column of §6.1.1a.
fn read_date(text: &str) -> Option<Date> {
    let (year, month, day) = if text.len() == 8 && all_digits(text) {
        (text.get(..4)?, text.get(4..6)?, text.get(6..)?)
    } else {
        let slashed = text.contains('/');
        let mut parts = text.split(if slashed { '/' } else { '-' });
        let (first, month, last) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        // The four-digit part is the year, so no order is ever guessed.
        // `YYYY/MM/DD` is not a form either implementation reads.
        if first.len() == 4 && !slashed {
            (first, month, last)
        } else {
            (last, month, first)
        }
    };

    if year.len() != 4 || !all_digits(year) {
        return None;
    }
    let year = year.parse().ok().filter(|year| *year > 0)?;
    let month = Month::try_from(short_number(month)?).ok()?;
    Date::from_calendar_date(year, month, short_number(day)?).ok()
}

/// The time column of §6.1.1a. A fraction needs seconds in front of it, and is
/// dropped: `render` writes whole seconds.
fn read_clock(text: &str) -> Option<Time> {
    let (text, fraction) = text
        .split_once(['.', ','])
        .map_or((text, None), |(whole, fraction)| (whole, Some(fraction)));

    let (hour, minute, second) = if text.contains(':') {
        let mut parts = text.split(':');
        let found = (parts.next()?, parts.next()?, parts.next());
        if parts.next().is_some() {
            return None;
        }
        found
    } else {
        // Whole pairs only, for the reason §6.1.1b gives.
        match text.len() {
            2 => (text, "00", None),
            4 => (text.get(..2)?, text.get(2..)?, None),
            6 => (text.get(..2)?, text.get(2..4)?, text.get(4..)),
            _ => return None,
        }
    };
    if fraction.is_some_and(|digits| second.is_none() || !all_digits(digits)) {
        return None;
    }

    Time::from_hms(
        short_number(hour)?,
        short_number(minute)?,
        short_number(second.unwrap_or("00"))?,
    )
    .ok()
}

/// The size of an offset, after its sign: `HH`, `HHMM` or `HH:MM`.
fn read_offset(text: &str) -> Option<UtcOffset> {
    // The same shapes as a time of day, and the same limits on each part.
    let (hours, minutes, seconds) = read_clock(text)?.as_hms();
    UtcOffset::from_hms(
        hours.try_into().ok()?,
        minutes.try_into().ok()?,
        seconds.try_into().ok()?,
    )
    .ok()
}

/// Parse a WPAS date/time (§6.1.2).
///
/// Returns a **UTC** value: WPAS carries no offset, and a naive datetime is
/// not a FHIR `dateTime`. A date-only value becomes midnight UTC, and one that
/// does carry an offset is converted.
///
/// `None` for a blank value and for one that cannot be read; the caller, which
/// knows the field, is the one to say so.
///
/// # Examples
///
/// ```
/// use xml_fhir_proms_transformer::mapping::to_fhir_datetime;
///
/// assert_eq!(
///     to_fhir_datetime("2026-08-22T09:15:00").as_deref(),
///     Some("2026-08-22T09:15:00Z")
/// );
/// assert_eq!(
///     to_fhir_datetime("22/8/2026 9:15").as_deref(),
///     Some("2026-08-22T09:15:00Z")
/// );
///
/// // A date alone is midnight.
/// assert_eq!(
///     to_fhir_datetime("2026-08-22").as_deref(),
///     Some("2026-08-22T00:00:00Z")
/// );
///
/// // Unparseable leaves the element unset, never a guess.
/// assert_eq!(to_fhir_datetime("not a date"), None);
/// ```
#[must_use]
pub fn to_fhir_datetime(raw: &str) -> Option<String> {
    read_utc(raw).map(render)
}

/// The start and end of something that begins at a WPAS date/time and lasts
/// `length` (§6.6).
///
/// `None` when the value cannot be read, and when the end would fall past the
/// last moment a FHIR `dateTime` can carry.
///
/// # Examples
///
/// ```
/// use time::Duration;
/// use xml_fhir_proms_transformer::mapping::to_fhir_period;
///
/// let half_an_hour = Duration::minutes(30);
/// assert_eq!(
///     to_fhir_period("2026-12-31 23:45", half_an_hour),
///     Some(("2026-12-31T23:45:00Z".into(), "2027-01-01T00:15:00Z".into()))
/// );
/// assert_eq!(to_fhir_period("9999-12-31 23:45", half_an_hour), None);
/// ```
#[must_use]
pub fn to_fhir_period(raw: &str, length: Duration) -> Option<(String, String)> {
    let start = read_utc(raw)?;
    let end = start.checked_add(length)?;
    Some((render(start), render(end)))
}

/// Read a WPAS date/time as a moment in UTC (§6.1.2).
fn read_utc(raw: &str) -> Option<OffsetDateTime> {
    let moment = Moment::read(raw)?;
    moment
        .date
        .with_time(moment.clock)
        .assume_offset(moment.offset)
        // The last hours of year 9999, and the first of year 1, have no UTC
        // equivalent a FHIR `dateTime` can carry.
        .checked_to_offset(UtcOffset::UTC)
        .filter(|at| at.year() > 0)
}

/// Parse a WPAS date (§6.1.1).
///
/// Accepts an ISO datetime as well, taking its date part **as written**: a
/// birth date does not move because its midnight was sent with an offset.
///
/// # Examples
///
/// ```
/// use xml_fhir_proms_transformer::mapping::to_fhir_date;
///
/// assert_eq!(to_fhir_date("2026-08-22").as_deref(), Some("2026-08-22"));
/// assert_eq!(to_fhir_date("22/08/2026").as_deref(), Some("2026-08-22"));
/// assert_eq!(to_fhir_date("20260822").as_deref(), Some("2026-08-22"));
/// assert_eq!(
///     to_fhir_date("2026-08-22T00:00:00+01:00").as_deref(),
///     Some("2026-08-22")
/// );
/// ```
#[must_use]
pub fn to_fhir_date(raw: &str) -> Option<String> {
    Moment::read(raw).map(|moment| iso_date(moment.date))
}

/// A date as FHIR spells it: zero-padded `YYYY-MM-DD`.
fn iso_date(date: Date) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

/// A datetime as FHIR spells it: `YYYY-MM-DDThh:mm:ssZ`. The `Z` is asserted,
/// not converted, because the source carries no zone (§6.1.2).
fn render(at: OffsetDateTime) -> String {
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        iso_date(at.date()),
        at.hour(),
        at.minute(),
        at.second()
    )
}

/// A person's name, split for FHIR (§6.1.3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersonName {
    /// Recognised titles, in source order (§6.1.3's list).
    pub prefixes: Vec<String>,
    /// Given names.
    pub given: Vec<String>,
    /// The family name.
    pub family: String,
}

impl PersonName {
    /// Whether anything usable was found; an empty name is omitted from the
    /// resource rather than emitted as `{}` (§6.0.1).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.prefixes.is_empty() && self.given.is_empty() && self.family.is_empty()
    }
}

/// Split a single WPAS name field (§6.1.3).
///
/// Two conventions occur and they are **opposite**, so the comma decides:
///
/// - `"Chess, James"` — family first, which is unambiguous.
/// - `"Dr James Chess"` — title, given names, then family last. This is the
///   opposite of the "surname, given" form used elsewhere in HL7, so
///   guessing wrongly swaps a clinician's names.
///
/// # Examples
///
/// ```
/// use xml_fhir_proms_transformer::mapping::split_person_name;
///
/// let spaced = split_person_name("Dr James Chess");
/// assert_eq!(spaced.prefixes, vec!["Dr"]);
/// assert_eq!(spaced.given, vec!["James"]);
/// assert_eq!(spaced.family, "Chess");
///
/// // A comma means family first.
/// let comma = split_person_name("Jones, Hannah");
/// assert_eq!(comma.family, "Jones");
/// assert_eq!(comma.given, vec!["Hannah"]);
/// ```
#[must_use]
pub fn split_person_name(person_name: &str) -> PersonName {
    let value = person_name.trim();
    if value.is_empty() {
        return PersonName::default();
    }

    let is_prefix = |token: &str| NAME_PREFIXES.contains(&token.to_ascii_uppercase().as_str());

    if let Some((family, remainder)) = value.split_once(',') {
        let tokens: Vec<&str> = remainder.split_whitespace().collect();

        return PersonName {
            prefixes: tokens
                .iter()
                .filter(|t| is_prefix(t))
                .map(|t| (*t).to_string())
                .collect(),
            given: tokens
                .iter()
                .filter(|t| !is_prefix(t))
                .map(|t| (*t).to_string())
                .collect(),
            family: family.trim().to_string(),
        };
    }

    let mut tokens: Vec<&str> = value.split_whitespace().collect();

    let mut prefixes = Vec::new();
    while tokens.first().is_some_and(|t| is_prefix(t)) {
        prefixes.push(tokens.remove(0).to_string());
    }

    // A value that was nothing but a title is not a usable name.
    let Some(family) = tokens.pop() else {
        return PersonName {
            prefixes,
            given: Vec::new(),
            family: String::new(),
        };
    };

    PersonName {
        prefixes,
        given: tokens.into_iter().map(ToString::to_string).collect(),
        family: family.to_string(),
    }
}

/// Join the parts of a `Reference.display`, skipping empty values.
///
/// `None` when nothing is available, so the element is omitted rather than
/// emitted blank.
///
/// # Examples
///
/// ```
/// use xml_fhir_proms_transformer::mapping::join_display;
///
/// assert_eq!(join_display(&["Ann", "Jones"]).as_deref(), Some("Ann Jones"));
/// assert_eq!(join_display(&["", "Jones"]).as_deref(), Some("Jones"));
/// assert_eq!(join_display(&["", "  "]), None);
/// ```
#[must_use]
pub fn join_display(parts: &[&str]) -> Option<String> {
    let present: Vec<&str> = parts
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();

    (!present.is_empty()).then(|| present.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_date_only_format_is_accepted() {
        // spec/16-proms-transformer.md §6.1.1 — the WPAS format is not
        // stated, so the common NHS and ISO representations all work.
        for raw in ["2026-08-22", "20260822", "22/08/2026", "22-08-2026"] {
            assert_eq!(to_fhir_date(raw).as_deref(), Some("2026-08-22"), "{raw}");
        }
    }

    #[test]
    fn every_date_time_format_is_accepted() {
        // §6.1.2.
        for raw in [
            "2026-08-22T09:15:00",
            "2026-08-22 09:15:00",
            "20260822091500",
            "22/08/2026 09:15:00",
        ] {
            assert_eq!(
                to_fhir_datetime(raw).as_deref(),
                Some("2026-08-22T09:15:00Z"),
                "{raw}"
            );
        }

        // Minute precision, seconds defaulting to zero.
        for raw in ["2026-08-22T09:15", "2026-08-22 09:15", "22/08/2026 09:15"] {
            assert_eq!(
                to_fhir_datetime(raw).as_deref(),
                Some("2026-08-22T09:15:00Z"),
                "{raw}"
            );
        }
    }

    #[test]
    fn the_forms_the_python_reads_are_read_to_the_same_moment() {
        // spec/16-proms-transformer.md §6.1.1a. The expected values are the
        // Python's own (`mapping_utils.py`, Python 3.13), not a reading of it.
        for (raw, expected) in [
            ("2026-10-07 9:30", "2026-10-07T09:30:00Z"),
            ("2026-10-07 0930", "2026-10-07T09:30:00Z"),
            ("2026-10-07 093015", "2026-10-07T09:30:15Z"),
            ("2026-10-07 09:30:00.000", "2026-10-07T09:30:00Z"),
            ("2026-10-07  09:30", "2026-10-07T09:30:00Z"),
            ("20261007T0930", "2026-10-07T09:30:00Z"),
            ("20261007 09:30", "2026-10-07T09:30:00Z"),
            ("7/10/2026 9:30", "2026-10-07T09:30:00Z"),
            ("2026-1-7 9:5", "2026-01-07T09:05:00Z"),
            ("2026-10-07t09:30:00 +00:00", "2026-10-07T09:30:00Z"),
            ("1980-05-01T00:00:00Z", "1980-05-01T00:00:00Z"),
            ("1980-05-01 00:00:00.0", "1980-05-01T00:00:00Z"),
            ("1/5/1980", "1980-05-01T00:00:00Z"),
            ("1-5-1980", "1980-05-01T00:00:00Z"),
        ] {
            assert_eq!(to_fhir_datetime(raw).as_deref(), Some(expected), "{raw}");
            assert_eq!(
                to_fhir_date(raw).as_deref(),
                expected.split('T').next(),
                "{raw}"
            );
        }
    }

    #[test]
    fn a_date_with_an_offset_keeps_the_day_that_was_written() {
        // §6.1.1 — a birth date must not move to the day before.
        for raw in [
            "1980-05-01T00:00:00+01:00",
            "1980-05-01T00:00+0100",
            "1980-05-01T23:30:00-05",
        ] {
            assert_eq!(to_fhir_date(raw).as_deref(), Some("1980-05-01"), "{raw}");
        }
        assert_eq!(
            to_fhir_datetime("1980-05-01T00:00:00+01:00").as_deref(),
            Some("1980-04-30T23:00:00Z")
        );
        assert_eq!(
            to_fhir_datetime("1980-05-01T23:30:00-05").as_deref(),
            Some("1980-05-02T04:30:00Z")
        );
    }

    #[test]
    fn an_ambiguous_or_impossible_value_is_not_guessed_at() {
        // §6.1.1b, then values neither implementation reads. The last two are
        // the ends of the calendar, where a conversion could overflow.
        for raw in [
            "2026111",
            "202608220915",
            "2026-W34-6",
            "2026-10-07 930",
            "2026-10-07 25:00",
            "2026-10-07 24:00",
            "2026-10-07 09:60",
            "2026-10-07 09:30 pm",
            "2026-10-07 09:30.5",
            "2026-10-07_09:30",
            "2026-10-07 09:30:00.",
            "2026-10-07T",
            "2026-10-07T00:00:00 09:30",
            "2026/10/07",
            "7/10/26",
            "09:30",
            "0000-01-01",
            "+026-10-07",
            "2026-10-07T09:30:00+",
            "2026-10-07T09:30:00+99:00",
        ] {
            assert_eq!(to_fhir_datetime(raw), None, "{raw}");
            assert_eq!(to_fhir_date(raw), None, "{raw}");
        }
        assert_eq!(to_fhir_datetime("9999-12-31T23:59:00-01:00"), None);
        assert_eq!(to_fhir_datetime("0001-01-01T00:00:00+01:00"), None);
    }

    #[test]
    fn a_naive_value_is_stamped_utc() {
        // §6.1.2 and §9.3 — THE assumption. If WPAS means Europe/London,
        // every one of these is an hour out for seven months of the year.
        assert!(
            to_fhir_datetime("2026-08-22T09:15:00")
                .unwrap()
                .ends_with('Z')
        );
    }

    #[test]
    fn a_value_carrying_its_own_offset_is_converted_not_relabelled() {
        // A payload that does supply an offset must not have it
        // overwritten — that would move the appointment.
        assert_eq!(
            to_fhir_datetime("2026-08-22T11:15:00+02:00").as_deref(),
            Some("2026-08-22T09:15:00Z")
        );
        assert_eq!(
            to_fhir_datetime("2026-08-22T09:15:00Z").as_deref(),
            Some("2026-08-22T09:15:00Z")
        );
    }

    #[test]
    fn a_date_only_value_becomes_midnight() {
        // §6.1.2's last resort.
        assert_eq!(
            to_fhir_datetime("2026-08-22").as_deref(),
            Some("2026-08-22T00:00:00Z")
        );
        assert_eq!(
            to_fhir_datetime("22/08/2026").as_deref(),
            Some("2026-08-22T00:00:00Z")
        );
    }

    #[test]
    fn a_datetime_supplied_where_a_date_is_wanted_keeps_its_date() {
        // §6.1.1.
        assert_eq!(
            to_fhir_date("2026-08-22T09:15:00").as_deref(),
            Some("2026-08-22")
        );
    }

    #[test]
    fn an_unparseable_value_leaves_the_element_unset() {
        // §6.0.1 — never a default. A birth date guessed as today, or an
        // appointment guessed as the epoch, is worse than a missing one.
        for raw in ["", "   ", "not a date", "2026-13-45", "99/99/9999", "🏥"] {
            assert_eq!(to_fhir_date(raw), None, "{raw:?}");
            assert_eq!(to_fhir_datetime(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn a_spaced_name_is_title_given_family() {
        // §6.1.3 — "Dr James Chess". This is the **opposite** of HL7's
        // usual surname-first, so getting it wrong swaps a clinician's
        // names rather than failing.
        let name = split_person_name("Dr James Chess");

        assert_eq!(name.prefixes, vec!["Dr"]);
        assert_eq!(name.given, vec!["James"]);
        assert_eq!(name.family, "Chess");
    }

    #[test]
    fn a_comma_name_is_family_first() {
        // §6.1.3 — "Jones, Hannah", the consultant form.
        let name = split_person_name("Jones, Hannah");

        assert_eq!(name.family, "Jones");
        assert_eq!(name.given, vec!["Hannah"]);
        assert_eq!(name.prefixes, [] as [std::string::String; 0]);
    }

    #[test]
    fn the_referrer_form_has_no_title_and_an_initial() {
        // §6.9 — "ARDERN-JONES L" is what a referral carries.
        let name = split_person_name("ARDERN-JONES L");

        assert_eq!(name.given, vec!["ARDERN-JONES"]);
        assert_eq!(name.family, "L");
    }

    #[test]
    fn several_titles_and_middle_names_are_kept() {
        let name = split_person_name("Prof Dr Ann Marie Jones");

        assert_eq!(name.prefixes, vec!["Prof", "Dr"]);
        assert_eq!(name.given, vec!["Ann", "Marie"]);
        assert_eq!(name.family, "Jones");
    }

    #[test]
    fn a_title_is_recognised_whatever_its_case_or_full_stop() {
        for raw in ["dr James Chess", "DR James Chess", "Dr. James Chess"] {
            let name = split_person_name(raw);
            assert_eq!(name.prefixes.len(), 1, "{raw}");
            assert_eq!(name.family, "Chess", "{raw}");
        }
    }

    #[test]
    fn a_title_inside_a_comma_name_is_still_a_prefix() {
        let name = split_person_name("Chess, Dr James");

        assert_eq!(name.family, "Chess");
        assert_eq!(name.prefixes, vec!["Dr"]);
        assert_eq!(name.given, vec!["James"]);
    }

    #[test]
    fn a_single_token_is_a_family_name() {
        let name = split_person_name("Chess");

        assert_eq!(name.family, "Chess");
        assert_eq!(name.given, [] as [std::string::String; 0]);
    }

    #[test]
    fn a_value_that_is_only_a_title_is_not_a_usable_name() {
        // Emitting `family: "Dr"` would put a title in a clinician's
        // surname on every downstream screen.
        let name = split_person_name("Dr");

        assert_eq!(name.prefixes, vec!["Dr"]);
        assert_eq!(name.family, "");
        assert_eq!(name.given, [] as [std::string::String; 0]);
    }

    #[test]
    fn an_empty_name_is_empty() {
        for raw in ["", "   "] {
            assert!(split_person_name(raw).is_empty(), "{raw:?}");
        }
    }

    #[test]
    fn a_display_skips_empty_parts_and_is_absent_when_there_are_none() {
        assert_eq!(
            join_display(&["Ann", "Jones"]).as_deref(),
            Some("Ann Jones")
        );
        assert_eq!(join_display(&["", "Jones"]).as_deref(), Some("Jones"));
        assert_eq!(join_display(&[" Ann ", " "]).as_deref(), Some("Ann"));
        assert_eq!(join_display(&["", "  "]), None);
        assert_eq!(join_display(&[]), None);
    }
}
