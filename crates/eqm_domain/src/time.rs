//! Canonical UTC, calendar-date, and duration primitives.

use jiff::SignedDuration;
use jiff::civil::{Date, DateTime, datetime};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::str::FromStr;
use std::time::SystemTime;

/// The exact ECMA regex for a canonical v2 UTC instant spelling.
///
/// Years 0001-9999, literal `Z`, and the minimal AutoSi fractional group of
/// 0/3/6/9 digits. It excludes leap-second notation (`:60`) and every redundant
/// fraction (`.000`, `.123000`, `.123456000`): a 3-digit group must be non-zero
/// and a 6- or 9-digit group must end in a non-zero digit group. Calendar
/// validity is a separate cross-field check.
pub const V2_UTC_PATTERN: &str = concat!(
    "^(000[1-9]|00[1-9][0-9]|0[1-9][0-9]{2}|[1-9][0-9]{3})",
    "-(0[1-9]|1[0-2])",
    "-(0[1-9]|[12][0-9]|3[01])",
    "T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9]",
    "(",
    r"\.[0-9]{2}[1-9]|\.[0-9][1-9][0-9]|\.[1-9][0-9]{2}",
    r"|\.[0-9]{3}([0-9]{2}[1-9]|[0-9][1-9][0-9]|[1-9][0-9]{2})",
    r"|\.[0-9]{6}([0-9]{2}[1-9]|[0-9][1-9][0-9]|[1-9][0-9]{2})",
    ")?Z$",
);

/// A canonical v2 UTC instant with exact nanoseconds.
///
/// This is the explicit v2 boundary: it rejects leap-second notation, years
/// outside 0001-9999, offsets, a missing `Z` and redundant fractional forms.
/// It never changes the retained v1 [`UtcInstant`] parser.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct UtcInstantV2(UtcInstant);

impl UtcInstantV2 {
    /// Returns whole Unix seconds when representable.
    #[must_use]
    pub const fn unix_seconds(self) -> i64 {
        self.0.unix_seconds()
    }

    /// Returns the nanosecond component.
    #[must_use]
    pub const fn subsec_nanos(self) -> u32 {
        self.0.subsec_nanos()
    }
}

impl Display for UtcInstantV2 {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, formatter)
    }
}

impl FromStr for UtcInstantV2 {
    type Err = TimeParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() < 20 || value.len() > 30 || !value.is_ascii() || !value.ends_with('Z') {
            return Err(TimeParseError::InvalidInstant);
        }
        if value.as_bytes().get(10) != Some(&b'T') {
            return Err(TimeParseError::NonCanonicalInstant);
        }
        let date = &value[0..10];
        let time = &value[11..value.len() - 1];
        if date.starts_with("0000") {
            return Err(TimeParseError::InvalidInstant);
        }
        let (base, fraction) = match time.split_once('.') {
            Some((base, fraction)) => (base, Some(fraction)),
            None => (time, None),
        };
        if base.len() != 8 {
            return Err(TimeParseError::NonCanonicalInstant);
        }
        if base.get(6..8) == Some("60") {
            return Err(TimeParseError::LeapSecond);
        }
        if let Some(fraction) = fraction
            && (!matches!(fraction.len(), 3 | 6 | 9)
                || !fraction.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(TimeParseError::NonCanonicalInstant);
        }
        value.parse().map(Self)
    }
}

/// A canonical UTC instant with nanosecond precision.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct UtcInstant {
    seconds: i64,
    nanos: u32,
    civil: DateTime,
}

const UNIX_EPOCH: DateTime = datetime(1970, 1, 1, 0, 0, 0, 0);
const NANOS_PER_SECOND: u32 = 1_000_000_000;

impl UtcInstant {
    /// Converts an explicit system time without reading the clock.
    pub fn from_system_time(value: SystemTime) -> Result<Self, TimeParseError> {
        let elapsed = match value.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(duration) => SignedDuration::try_from(duration),
            Err(error) => SignedDuration::try_from(error.duration()).map(|duration| -duration),
        }
        .map_err(|_| TimeParseError::InvalidInstant)?;
        let nanos = elapsed.subsec_nanos();
        let seconds = elapsed.as_secs() - i64::from(nanos < 0);
        Self::from_unix_parts(seconds, nanos.rem_euclid(NANOS_PER_SECOND as i32) as u32)
    }

    /// Constructs a representable UTC instant from Unix seconds and ordinary nanoseconds.
    pub fn from_unix_parts(seconds: i64, nanos: u32) -> Result<Self, TimeParseError> {
        if nanos >= NANOS_PER_SECOND {
            return Err(TimeParseError::InvalidInstant);
        }
        let civil = UNIX_EPOCH
            .checked_add(SignedDuration::from_secs(seconds))
            .and_then(|civil| civil.with().subsec_nanosecond(nanos as i32).build())
            .map_err(|_| TimeParseError::InvalidInstant)?;
        if civil.year() < 0 {
            return Err(TimeParseError::InvalidInstant);
        }
        Ok(Self {
            seconds,
            nanos,
            civil,
        })
    }

    /// Returns the calendar date at this exact UTC instant.
    #[must_use]
    pub fn calendar_date(self) -> CalendarDate {
        CalendarDate(self.civil.date())
    }

    /// Returns whole Unix seconds when representable.
    #[must_use]
    pub const fn unix_seconds(self) -> i64 {
        self.seconds
    }

    /// Returns the nanosecond component.
    #[must_use]
    pub const fn subsec_nanos(self) -> u32 {
        self.nanos
    }
}

impl Display for UtcInstant {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let leap = self.nanos >= NANOS_PER_SECOND;
        let second = if leap { 60 } else { self.civil.second() };
        write!(
            formatter,
            "{}T{:02}:{:02}:{second:02}",
            self.civil.date(),
            self.civil.hour(),
            self.civil.minute(),
        )?;
        let fraction = self.nanos % NANOS_PER_SECOND;
        match fraction {
            0 => {}
            value if value.is_multiple_of(1_000_000) => {
                write!(formatter, ".{:03}", value / 1_000_000)?
            }
            value if value.is_multiple_of(1_000) => write!(formatter, ".{:06}", value / 1_000)?,
            value => write!(formatter, ".{value:09}")?,
        }
        formatter.write_str("Z")
    }
}

impl FromStr for UtcInstant {
    type Err = TimeParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let Some(civil_text) = value.strip_suffix('Z') else {
            return Err(TimeParseError::NonUtcInstant);
        };
        if civil_text.len() < 19
            || !civil_text.is_ascii()
            || !civil_text.as_bytes()[..4].iter().all(u8::is_ascii_digit)
            || civil_text.as_bytes()[4] != b'-'
            || civil_text.as_bytes()[7] != b'-'
            || !matches!(civil_text.as_bytes()[10], b'T' | b't' | b' ')
            || civil_text.as_bytes()[13] != b':'
            || civil_text.as_bytes()[16] != b':'
            || (civil_text.len() > 19
                && (civil_text.len() == 20
                    || civil_text.as_bytes()[19] != b'.'
                    || !civil_text.as_bytes()[20..].iter().all(u8::is_ascii_digit)))
        {
            return Err(TimeParseError::InvalidInstant);
        }
        // Preserve the v1 leap-second representation and the historical
        // treatment of excess fractional digits as a noncanonical spelling.
        let leap = &civil_text[17..19] == "60";
        let civil_text = &civil_text[..civil_text.len().min(29)];
        let civil: DateTime = if leap {
            format!("{}59{}", &civil_text[..17], &civil_text[19..]).parse()
        } else {
            civil_text.parse()
        }
        .map_err(|_| TimeParseError::InvalidInstant)?;
        let duration = UNIX_EPOCH.duration_until(civil);
        let seconds = duration.as_secs() - i64::from(duration.subsec_nanos() < 0);
        let nanos = civil.subsec_nanosecond() as u32 + u32::from(leap) * NANOS_PER_SECOND;
        let instant = Self {
            seconds,
            nanos,
            civil,
        };
        if instant.to_string() != value {
            return Err(TimeParseError::NonCanonicalInstant);
        }
        Ok(instant)
    }
}

/// A Gregorian calendar date in exact `YYYY-MM-DD` form.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CalendarDate(Date);

impl Display for CalendarDate {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, formatter)
    }
}

impl CalendarDate {
    /// Returns the nonnegative whole-day distance to a later or equal date.
    #[must_use]
    pub fn days_until(self, later: Self) -> Option<u64> {
        u64::try_from(self.0.duration_until(later.0).as_secs() / 86_400).ok()
    }
}

impl FromStr for CalendarDate {
    type Err = TimeParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() != 10 || !value.is_ascii() {
            return Err(TimeParseError::InvalidDate);
        }
        let parsed = value.parse().map_err(|_| TimeParseError::InvalidDate)?;
        let date = Self(parsed);
        if date.to_string() != value || value.starts_with("0000") {
            return Err(TimeParseError::InvalidDate);
        }
        Ok(date)
    }
}

/// A nonnegative duration represented by bounded integer milliseconds.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DurationMillis(u64);

impl DurationMillis {
    /// A duration of zero milliseconds.
    pub const ZERO: Self = Self(0);

    /// Largest value that converts losslessly to the signed runtime duration APIs.
    pub const MAX: u64 = i64::MAX as u64;

    /// Creates a bounded millisecond duration.
    pub const fn new(milliseconds: u64) -> Result<Self, TimeParseError> {
        if milliseconds > Self::MAX {
            Err(TimeParseError::DurationOverflow)
        } else {
            Ok(Self(milliseconds))
        }
    }

    /// Returns the exact millisecond count.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl Display for DurationMillis {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl FromStr for DurationMillis {
    type Err = TimeParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty()
            || (value.len() > 1 && value.starts_with('0'))
            || !value.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(TimeParseError::InvalidDuration);
        }
        let value = value
            .parse::<u64>()
            .map_err(|_| TimeParseError::DurationOverflow)?;
        Self::new(value)
    }
}

/// Date, instant, or duration validation failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimeParseError {
    /// The instant was malformed or outside the supported range.
    InvalidInstant,
    /// The instant used a non-`Z` offset.
    NonUtcInstant,
    /// The instant was valid but not in canonical wire form.
    NonCanonicalInstant,
    /// The instant used leap-second notation, which v2 rejects.
    LeapSecond,
    /// The calendar date was invalid or noncanonical.
    InvalidDate,
    /// The duration was malformed or noncanonical.
    InvalidDuration,
    /// The duration exceeded the signed runtime boundary.
    DurationOverflow,
}

impl Display for TimeParseError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidInstant => "invalid UTC instant",
            Self::NonUtcInstant => "UTC instant requires the Z suffix",
            Self::NonCanonicalInstant => "UTC instant is not in canonical form",
            Self::LeapSecond => "leap seconds are not a supported UTC instant",
            Self::InvalidDate => "invalid calendar date",
            Self::InvalidDuration => "invalid millisecond duration",
            Self::DurationOverflow => "millisecond duration exceeds its bound",
        })
    }
}

impl Error for TimeParseError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_instants_round_trip_and_order() -> Result<(), TimeParseError> {
        let first: UtcInstant = "2026-08-07T12:00:00Z".parse()?;
        let fractional: UtcInstant = "2026-08-07T12:00:00.123456789Z".parse()?;
        let later: UtcInstant = "2026-08-07T12:00:01Z".parse()?;
        assert_eq!(first.to_string(), "2026-08-07T12:00:00Z");
        assert_eq!(fractional.subsec_nanos(), 123_456_789);
        assert!(first < fractional && fractional < later);
        Ok(())
    }

    #[test]
    fn historical_utc_round_trips_leap_and_pre_epoch_values() -> Result<(), TimeParseError> {
        let before_epoch: UtcInstant = "1969-12-31T23:59:59.999999999Z".parse()?;
        assert_eq!(before_epoch.unix_seconds(), -1);
        assert_eq!(before_epoch.subsec_nanos(), 999_999_999);
        assert_eq!(
            UtcInstant::from_system_time(
                SystemTime::UNIX_EPOCH - std::time::Duration::from_nanos(1)
            )?,
            before_epoch
        );
        let base: UtcInstant = "2016-12-31T23:59:59.999999999Z".parse()?;
        let leap: UtcInstant = "2016-12-31T23:59:60.001Z".parse()?;
        let next: UtcInstant = "2017-01-01T00:00:00Z".parse()?;
        assert!(base < leap && leap < next);
        assert_eq!(base.unix_seconds(), leap.unix_seconds());
        assert_eq!(leap.subsec_nanos(), 1_001_000_000);
        assert_eq!(leap.to_string(), "2016-12-31T23:59:60.001Z");
        assert_eq!(
            "0000-01-01T00:00:00Z".parse::<UtcInstant>()?.to_string(),
            "0000-01-01T00:00:00Z"
        );
        let final_day = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(253_402_214_400);
        assert_eq!(
            UtcInstant::from_system_time(final_day)?.to_string(),
            "9999-12-31T00:00:00Z"
        );
        Ok(())
    }

    #[test]
    fn non_utc_and_noncanonical_instants_fail_closed() {
        for (value, error) in [
            ("2026-08-07T12:00:00+00:00", TimeParseError::NonUtcInstant),
            ("2026-08-07T12:00:00-04:00", TimeParseError::NonUtcInstant),
            ("2026-08-07 12:00:00Z", TimeParseError::NonCanonicalInstant),
            (
                "2026-08-07T12:00:00.000Z",
                TimeParseError::NonCanonicalInstant,
            ),
            ("not-time", TimeParseError::NonUtcInstant),
        ] {
            assert_eq!(value.parse::<UtcInstant>(), Err(error));
        }
    }

    #[test]
    fn v2_instants_accept_only_canonical_forms() -> Result<(), TimeParseError> {
        for value in [
            "0001-01-01T00:00:00Z",
            "2026-01-02T03:04:05Z",
            "2026-01-02T03:04:05.100Z",
            "2026-01-02T03:04:05.000001Z",
            "2026-01-02T03:04:05.000000001Z",
            "9999-12-31T23:59:59Z",
        ] {
            let instant: UtcInstantV2 = value.parse()?;
            assert_eq!(instant.to_string(), value);
        }
        assert_eq!(
            "2026-01-02T03:04:05.123456789Z"
                .parse::<UtcInstantV2>()?
                .subsec_nanos(),
            123_456_789
        );
        for value in [
            "2016-12-31T23:59:60Z",
            "2016-12-31T23:59:60.000Z",
            "0000-01-01T00:00:00Z",
            "2026-01-02T03:04:05.1Z",
            "2026-01-02T03:04:05.000Z",
            "2026-01-02T03:04:05.000000Z",
            "2026-01-02T03:04:05+00:00",
            "2026-01-02T03:04:05",
            "2026-02-30T00:00:00Z",
            "2026-01-02 03:04:05Z",
        ] {
            assert!(value.parse::<UtcInstantV2>().is_err(), "accepted {value}");
        }
        assert_eq!(
            "2016-12-31T23:59:60Z".parse::<UtcInstantV2>().err(),
            Some(TimeParseError::LeapSecond)
        );
        Ok(())
    }

    #[test]
    fn calendar_dates_validate_leap_and_format_boundaries() -> Result<(), TimeParseError> {
        let leap: CalendarDate = "2024-02-29".parse()?;
        assert_eq!(leap.to_string(), "2024-02-29");
        for invalid in [
            "2023-02-29",
            "2024-2-29",
            "0000-01-01",
            "2024-13-01",
            "+2024-01-01",
        ] {
            assert_eq!(
                invalid.parse::<CalendarDate>(),
                Err(TimeParseError::InvalidDate)
            );
        }
        Ok(())
    }

    #[test]
    fn durations_reject_noncanonical_and_overflow_values() -> Result<(), TimeParseError> {
        let zero: DurationMillis = "0".parse()?;
        let maximum = DurationMillis::new(DurationMillis::MAX)?;
        assert_eq!(zero.get(), 0);
        assert_eq!(maximum.to_string(), DurationMillis::MAX.to_string());
        assert_eq!(
            DurationMillis::new(DurationMillis::MAX + 1),
            Err(TimeParseError::DurationOverflow)
        );
        for invalid in ["", "00", "+1", "-1", "1.0", "18446744073709551616"] {
            assert!(
                invalid.parse::<DurationMillis>().is_err(),
                "accepted {invalid}"
            );
        }
        Ok(())
    }
}
