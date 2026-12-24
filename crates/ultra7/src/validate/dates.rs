//! Date and time texts, checked as calendar dates and not only as digits.

use time::{Date, Month};

/// The number that `digits` ASCII digits at the start of `text` spell, and
/// what follows them.
fn number(text: &str, digits: usize) -> Option<(u16, &str)> {
    let (head, tail) = text.split_at_checked(digits)?;
    if head.is_empty() || !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((head.parse().ok()?, tail))
}

/// Whether there is such a day.
fn is_day(year: u16, month: u16, day: u16) -> bool {
    let (Ok(month), Ok(day)) = (u8::try_from(month), u8::try_from(day)) else {
        return false;
    };
    Month::try_from(month)
        .is_ok_and(|month| Date::from_calendar_date(i32::from(year), month, day).is_ok())
}

/// Whether `text` is `hh<separator>mm`, and an hour and minute.
fn is_hours_minutes(text: &str, separator: &str) -> bool {
    fn read(text: &str, separator: &str) -> Option<bool> {
        let (hours, rest) = number(text, 2)?;
        let (minutes, rest) = number(rest.strip_prefix(separator)?, 2)?;
        Some(rest.is_empty() && hours <= 23 && minutes <= 59)
    }
    read(text, separator).unwrap_or(false)
}

/// An HL7 date and time: `YYYY[MM[DD[HH[MM[SS[.S[S[S[S]]]]]]]]][+/-ZZZZ]`.
pub(super) fn is_hl7(text: &str) -> bool {
    fn read(text: &str) -> Option<bool> {
        let (main, zone) = match text.find(['+', '-']) {
            Some(at) => text.split_at_checked(at)?,
            None => (text, ""),
        };
        if let Some(zone) = zone.strip_prefix(['+', '-'])
            && !is_hours_minutes(zone, "")
        {
            return Some(false);
        }
        let (whole, fraction) = main
            .split_once('.')
            .map_or((main, None), |(whole, fraction)| (whole, Some(fraction)));
        if let Some(fraction) = fraction
            && (whole.len() != 14
                || !(1..=4).contains(&fraction.len())
                || !fraction.bytes().all(|b| b.is_ascii_digit()))
        {
            return Some(false);
        }
        let (year, mut rest) = number(whole, 4)?;
        // Month, day, hour, minute, second: each only after the one before.
        let mut parts = [1_u16, 1, 0, 0, 0];
        for part in &mut parts {
            if rest.is_empty() {
                break;
            }
            (*part, rest) = number(rest, 2)?;
        }
        let [month, day, hour, minute, second] = parts;
        Some(
            rest.is_empty()
                && is_day(year, month, day)
                && hour <= 23
                && minute <= 59
                && second <= 59,
        )
    }
    read(text).unwrap_or(false)
}

/// A FHIR `date`: `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
pub(super) fn is_fhir_date(text: &str) -> bool {
    fn read(text: &str) -> Option<bool> {
        let (year, rest) = number(text, 4)?;
        if rest.is_empty() {
            return Some(true);
        }
        let (month, rest) = number(rest.strip_prefix('-')?, 2)?;
        if rest.is_empty() {
            return Some(is_day(year, month, 1));
        }
        let (day, rest) = number(rest.strip_prefix('-')?, 2)?;
        Some(rest.is_empty() && is_day(year, month, day))
    }
    read(text).unwrap_or(false)
}

/// A FHIR `dateTime`: a `date`, or a full date with seconds and a zone.
pub(super) fn is_fhir_datetime(text: &str) -> bool {
    fn read(date: &str, time: &str) -> Option<bool> {
        let (clock, seconds) = time.split_at_checked(5)?;
        let (second, rest) = number(seconds.strip_prefix(':')?, 2)?;
        let zone = match rest.strip_prefix('.') {
            Some(fraction) => {
                let zone = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
                if zone.len() == fraction.len() {
                    return Some(false);
                }
                zone
            }
            None => rest,
        };
        let zoned = zone == "Z"
            || zone
                .strip_prefix(['+', '-'])
                .is_some_and(|offset| is_hours_minutes(offset, ":"));
        // A `dateTime` may say 60, for a leap second.
        Some(
            date.len() == 10
                && is_fhir_date(date)
                && is_hours_minutes(clock, ":")
                && second <= 60
                && zoned,
        )
    }
    match text.split_once('T') {
        None => is_fhir_date(text),
        Some((date, time)) => read(date, time).unwrap_or(false),
    }
}

/// A date as WPAS writes one: `YYYY-MM-DD` (a time may follow),
/// `DD/MM/YYYY` or `YYYYMMDD`.
pub(super) fn is_wpas(text: &str) -> bool {
    fn uk(text: &str) -> Option<bool> {
        let (day, rest) = number(text, 2)?;
        let (month, rest) = number(rest.strip_prefix('/')?, 2)?;
        let (year, rest) = number(rest.strip_prefix('/')?, 4)?;
        Some(rest.is_empty() && is_day(year, month, day))
    }
    fn time(text: &str) -> Option<bool> {
        let (clock, rest) = text.split_at_checked(5)?;
        let rest = match rest.strip_prefix(':') {
            Some(seconds) => {
                let (second, rest) = number(seconds, 2)?;
                if second > 59 {
                    return Some(false);
                }
                rest
            }
            None => rest,
        };
        let zoned = rest.is_empty()
            || rest == "Z"
            || rest
                .strip_prefix(['+', '-'])
                .is_some_and(|zone| is_hours_minutes(zone, ":") || is_hours_minutes(zone, ""));
        Some(is_hours_minutes(clock, ":") && zoned)
    }
    if text.contains('/') {
        return uk(text).unwrap_or(false);
    }
    if text.len() == 8 && !text.contains('-') {
        return is_hl7(text);
    }
    match text.split_once(['T', ' ']) {
        None => text.len() == 10 && is_fhir_date(text),
        Some((date, clock)) => {
            date.len() == 10 && is_fhir_date(date) && time(clock).unwrap_or(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `§11.4.1`: a date that is not in the calendar is not a date.
    #[test]
    fn hl7_times_are_checked_against_the_calendar() {
        for good in [
            "2026",
            "202601",
            "20260131",
            "2026013109",
            "20260131093000",
            "20260131093000.1234",
            "20260131093000+0100",
            "20240229",
        ] {
            assert!(is_hl7(good), "{good}");
        }
        for bad in [
            "",
            "BADDATE",
            "20261301",
            "20260230",
            "20250229",
            "2026013125",
            "2026013",
            "20260131093000.12345",
            "202601310930.1",
            "20260131093000+01",
            "2025-05-05 23:23:32",
            "２０２６",
        ] {
            assert!(!is_hl7(bad), "{bad}");
        }
    }

    #[test]
    fn fhir_dates_and_times() {
        for good in ["2026", "2026-02", "2026-02-28"] {
            assert!(is_fhir_date(good) && is_fhir_datetime(good), "{good}");
        }
        for bad in [
            "15-01-1985",
            "2026-2-1",
            "2026-02-30",
            "2026-13",
            "20260228",
            "",
        ] {
            assert!(!is_fhir_date(bad), "{bad}");
        }
        for good in [
            "2026-02-28T09:30:00Z",
            "2026-02-28T09:30:00.123+01:00",
            "2026-02-28T23:59:60Z",
        ] {
            assert!(is_fhir_datetime(good), "{good}");
            assert!(!is_fhir_date(good), "{good}");
        }
        for bad in [
            "2026-02-28T09:30Z",
            "2026-02-28T09:30:00",
            "2026-02-28T24:00:00Z",
            "2026-02-28T09:30:00.Z",
            "2026-02T09:30:00Z",
        ] {
            assert!(!is_fhir_datetime(bad), "{bad}");
        }
    }

    #[test]
    fn wpas_dates() {
        for good in [
            "2026-08-03",
            "03/08/2026",
            "20260803",
            "2026-08-03T09:30",
            "2026-08-03 09:30:00",
            "2026-08-03T09:30:00+01:00",
        ] {
            assert!(is_wpas(good), "{good}");
        }
        for bad in [
            "not-a-date",
            "31/02/2026",
            "2026-08",
            "08/2026",
            "2026-08-03T9:30",
        ] {
            assert!(!is_wpas(bad), "{bad}");
        }
    }
}
