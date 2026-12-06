//! CF time: units such as `days since 2000-01-01 00:00:00` and the CF
//! calendars. Enough to move the time values of one file into the units of
//! another, and to show a value as a date in messages.
//!
//! Every CF calendar has days of exactly 86400 s, so between two reference
//! dates of the same calendar the conversion is a constant offset. Months
//! and years are not fixed lengths: values in those units are only taken as
//! they are, when all files use the same units.

use std::fmt;

/// A CF calendar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Calendar {
    /// Julian before 1582-10-15, Gregorian from then on (`gregorian` too).
    Standard,
    ProlepticGregorian,
    Julian,
    /// `noleap`, `365_day`.
    NoLeap,
    /// `all_leap`, `366_day`.
    AllLeap,
    /// `360_day`: twelve months of 30 days.
    Day360,
}

const DAYS_BEFORE_MONTH: [i64; 13] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 365];
const DAYS_BEFORE_MONTH_LEAP: [i64; 13] =
    [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335, 366];

/// Julian day number of 1970-01-01 (Gregorian): day numbers of the
/// Gregorian-like calendars count from there.
const UNIX_JDN: i64 = 2_440_588;
/// Julian day number of 1582-10-15, the first Gregorian day of `standard`.
const GREGORIAN_START_JDN: i64 = 2_299_161;

impl Calendar {
    /// The calendar named by a `calendar` attribute; none means `standard`.
    pub fn parse(name: Option<&str>) -> Result<Self, String> {
        let name = name
            .map(|n| n.trim().to_ascii_lowercase())
            .unwrap_or_default();
        Ok(match name.as_str() {
            "" | "standard" | "gregorian" => Calendar::Standard,
            "proleptic_gregorian" => Calendar::ProlepticGregorian,
            "julian" => Calendar::Julian,
            "noleap" | "365_day" => Calendar::NoLeap,
            "all_leap" | "366_day" => Calendar::AllLeap,
            "360_day" => Calendar::Day360,
            other => return Err(format!("unknown calendar {other:?}")),
        })
    }

    fn days_in_month(self, year: i64, month: u32) -> u32 {
        let leap = match self {
            Calendar::NoLeap => false,
            Calendar::AllLeap => true,
            Calendar::Day360 => return 30,
            Calendar::Julian => year.rem_euclid(4) == 0,
            Calendar::ProlepticGregorian => gregorian_leap(year),
            Calendar::Standard if year > 1582 => gregorian_leap(year),
            Calendar::Standard => year.rem_euclid(4) == 0,
        };
        let table = if leap {
            &DAYS_BEFORE_MONTH_LEAP
        } else {
            &DAYS_BEFORE_MONTH
        };
        (table[month as usize] - table[month as usize - 1]) as u32
    }

    /// Seconds from this calendar's origin to the start of `year-month-day`.
    pub fn seconds(self, year: i64, month: u32, day: u32) -> Result<f64, String> {
        Ok(self.day_number(year, month, day)? as f64 * 86400.0)
    }

    /// The first day of the month after `year-month`, as (year, month).
    pub fn next_month(year: i64, month: u32) -> (i64, u32) {
        if month == 12 {
            (year + 1, 1)
        } else {
            (year, month + 1)
        }
    }

    /// Days from this calendar's origin to `year-month-day`.
    pub fn day_number(self, year: i64, month: u32, day: u32) -> Result<i64, String> {
        if !(1..=12).contains(&month) || day < 1 || day > self.days_in_month(year, month) {
            return Err(format!(
                "{year:04}-{month:02}-{day:02} is not a date in the {self} calendar"
            ));
        }
        let (m, d) = (month as i64, day as i64);
        Ok(match self {
            Calendar::ProlepticGregorian => gregorian_jdn(year, m, d) - UNIX_JDN,
            Calendar::Julian => julian_jdn(year, m, d) - UNIX_JDN,
            Calendar::Standard => {
                if (year, month, day) >= (1582, 10, 15) {
                    gregorian_jdn(year, m, d) - UNIX_JDN
                } else if (year, month, day) <= (1582, 10, 4) {
                    julian_jdn(year, m, d) - UNIX_JDN
                } else {
                    return Err(format!(
                        "{year:04}-{month:02}-{day:02} falls in the days the standard calendar skips"
                    ));
                }
            }
            Calendar::NoLeap => year * 365 + DAYS_BEFORE_MONTH[month as usize - 1] + d - 1,
            Calendar::AllLeap => year * 366 + DAYS_BEFORE_MONTH_LEAP[month as usize - 1] + d - 1,
            Calendar::Day360 => year * 360 + (m - 1) * 30 + d - 1,
        })
    }

    /// The date of a day number (inverse of [`Calendar::day_number`]).
    pub fn date(self, days: i64) -> (i64, u32, u32) {
        match self {
            Calendar::ProlepticGregorian => gregorian_date(days + UNIX_JDN),
            Calendar::Julian => julian_date(days + UNIX_JDN),
            Calendar::Standard if days + UNIX_JDN >= GREGORIAN_START_JDN => {
                gregorian_date(days + UNIX_JDN)
            }
            Calendar::Standard => julian_date(days + UNIX_JDN),
            Calendar::NoLeap | Calendar::AllLeap => {
                let (len, table) = if self == Calendar::NoLeap {
                    (365, &DAYS_BEFORE_MONTH)
                } else {
                    (366, &DAYS_BEFORE_MONTH_LEAP)
                };
                let (year, doy) = (days.div_euclid(len), days.rem_euclid(len));
                let month = (1..=12).find(|&m| doy < table[m]).unwrap_or(12);
                (year, month as u32, (doy - table[month - 1] + 1) as u32)
            }
            Calendar::Day360 => {
                let (year, doy) = (days.div_euclid(360), days.rem_euclid(360));
                (year, (doy / 30 + 1) as u32, (doy % 30 + 1) as u32)
            }
        }
    }
}

impl fmt::Display for Calendar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Calendar::Standard => "standard",
            Calendar::ProlepticGregorian => "proleptic_gregorian",
            Calendar::Julian => "julian",
            Calendar::NoLeap => "noleap",
            Calendar::AllLeap => "all_leap",
            Calendar::Day360 => "360_day",
        })
    }
}

fn gregorian_leap(year: i64) -> bool {
    year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0)
}

fn gregorian_jdn(y: i64, m: i64, d: i64) -> i64 {
    let a = (14 - m).div_euclid(12);
    let (y, m) = (y + 4800 - a, m + 12 * a - 3);
    d + (153 * m + 2).div_euclid(5) + 365 * y + y.div_euclid(4) - y.div_euclid(100)
        + y.div_euclid(400)
        - 32045
}

fn julian_jdn(y: i64, m: i64, d: i64) -> i64 {
    let a = (14 - m).div_euclid(12);
    let (y, m) = (y + 4800 - a, m + 12 * a - 3);
    d + (153 * m + 2).div_euclid(5) + 365 * y + y.div_euclid(4) - 32083
}

fn gregorian_date(jdn: i64) -> (i64, u32, u32) {
    let a = jdn + 32044;
    let b = (4 * a + 3).div_euclid(146_097);
    let c = a - (146_097 * b).div_euclid(4);
    finish_date(c, 100 * b)
}

fn julian_date(jdn: i64) -> (i64, u32, u32) {
    finish_date(jdn + 32082, 0)
}

fn finish_date(c: i64, century_years: i64) -> (i64, u32, u32) {
    let d = (4 * c + 3).div_euclid(1461);
    let e = c - (1461 * d).div_euclid(4);
    let m = (5 * e + 2).div_euclid(153);
    let day = e - (153 * m + 2).div_euclid(5) + 1;
    let month = m + 3 - 12 * m.div_euclid(10);
    let year = century_years + d - 4800 + m.div_euclid(10);
    (year, month as u32, day as u32)
}

/// The unit of a time value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unit {
    /// A fixed length in seconds (seconds up to weeks).
    Seconds(f64),
    /// Months or years: no fixed length, never converted.
    Calendrical,
}

/// Parsed `UNIT since REFERENCE` together with its calendar.
#[derive(Clone, Debug, PartialEq)]
pub struct TimeUnits {
    pub unit: Unit,
    pub calendar: Calendar,
    /// Day number of the reference date.
    pub ref_day: i64,
    /// Seconds into that day, time zone already applied.
    pub ref_seconds: f64,
}

impl TimeUnits {
    pub fn parse(units: &str, calendar: Calendar) -> Result<Self, String> {
        let bad = || format!("time units {units:?} are not of the form \"UNIT since DATE\"");
        let lower = units.trim().to_ascii_lowercase();
        let (unit, reference) = lower.split_once(" since ").ok_or_else(bad)?;
        let unit = match unit.trim() {
            "microsecond" | "microseconds" | "us" => Unit::Seconds(1e-6),
            "millisecond" | "milliseconds" | "msec" | "msecs" | "ms" => Unit::Seconds(1e-3),
            "second" | "seconds" | "sec" | "secs" | "s" => Unit::Seconds(1.0),
            "minute" | "minutes" | "min" | "mins" => Unit::Seconds(60.0),
            "hour" | "hours" | "hr" | "hrs" | "h" => Unit::Seconds(3600.0),
            "day" | "days" | "d" => Unit::Seconds(86400.0),
            "week" | "weeks" => Unit::Seconds(7.0 * 86400.0),
            "month" | "months" | "year" | "years" => Unit::Calendrical,
            _ => return Err(bad()),
        };
        let (ref_day, ref_seconds) = parse_reference(reference.trim(), calendar)
            .map_err(|e| format!("time units {units:?}: {e}"))?;
        Ok(TimeUnits {
            unit,
            calendar,
            ref_day,
            ref_seconds,
        })
    }

    /// Seconds since this calendar's origin for `value` in these units;
    /// `None` for months and years.
    pub fn absolute(&self, value: f64) -> Option<f64> {
        match self.unit {
            Unit::Seconds(s) => Some(self.ref_day as f64 * 86400.0 + self.ref_seconds + value * s),
            Unit::Calendrical => None,
        }
    }

    /// The value in these units of `seconds` since this calendar's origin
    /// (inverse of [`TimeUnits::absolute`]).
    pub fn from_absolute(&self, seconds: f64) -> Option<f64> {
        match self.unit {
            Unit::Seconds(s) => {
                Some((seconds - self.ref_day as f64 * 86400.0 - self.ref_seconds) / s)
            }
            Unit::Calendrical => None,
        }
    }

    /// Seconds per unit; `None` for months and years.
    pub fn seconds_per_unit(&self) -> Option<f64> {
        match self.unit {
            Unit::Seconds(s) => Some(s),
            Unit::Calendrical => None,
        }
    }

    /// `value` given in `self`, expressed in `target`; `None` for months
    /// and years, or across calendars.
    pub fn convert(&self, value: f64, target: &TimeUnits) -> Option<f64> {
        if self.calendar != target.calendar {
            return None;
        }
        let Unit::Seconds(per_unit) = target.unit else {
            return None;
        };
        // Offset of the two reference points first, so values keep their
        // precision when both units are the same (the common case).
        let offset = (self.ref_day - target.ref_day) as f64 * 86400.0
            + (self.ref_seconds - target.ref_seconds);
        match self.unit {
            Unit::Seconds(s) if s == per_unit => Some(value + offset / per_unit),
            Unit::Seconds(s) => Some((value * s + offset) / per_unit),
            Unit::Calendrical => None,
        }
    }

    /// `value` as a date, e.g. `2024-06-01` or `2024-06-01 12:00:00`.
    pub fn format(&self, value: f64) -> String {
        let Some(seconds) = self.absolute(value) else {
            return format!("{value}");
        };
        let day = (seconds / 86400.0).floor();
        let rest = (seconds - day * 86400.0).round() as i64;
        let (y, m, d) = self.calendar.date(day as i64);
        if rest == 0 {
            format!("{y:04}-{m:02}-{d:02}")
        } else {
            format!(
                "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
                rest / 3600,
                rest % 3600 / 60,
                rest % 60
            )
        }
    }
}

/// `YYYY-MM-DD[( |T)HH:MM[:SS[.f]]][ ][Z|UTC|±HH[:MM]]` as (day number,
/// seconds into the day in UTC).
fn parse_reference(text: &str, calendar: Calendar) -> Result<(i64, f64), String> {
    let text = text.trim();
    let (sign, body) = match text.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, text.strip_prefix('+').unwrap_or(text)),
    };
    let (date, rest) = match body.find(['T', 't', ' ']) {
        Some(i) => (&body[..i], body[i + 1..].trim()),
        None => (body, ""),
    };
    let mut parts = date.split('-');
    let number = |p: Option<&str>, what: &str| -> Result<i64, String> {
        p.and_then(|p| p.trim().parse::<i64>().ok())
            .ok_or_else(|| format!("cannot read the {what} of {text:?}"))
    };
    let year = sign * number(parts.next(), "year")?;
    let month = parts.next().map_or(Ok(1), |m| number(Some(m), "month"))?;
    let day = parts.next().map_or(Ok(1), |d| number(Some(d), "day"))?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(format!("cannot read the date {text:?}"));
    }
    let day_number = calendar.day_number(year, month as u32, day as u32)?;

    // Time of day and time zone.
    let (clock, zone) = split_zone(rest);
    let mut seconds = 0.0;
    if !clock.is_empty() {
        let mut fields = clock.split(':');
        let mut next = |what: &str| -> Result<f64, String> {
            fields.next().map_or(Ok(0.0), |f| {
                f.parse::<f64>()
                    .map_err(|_| format!("cannot read the {what} of {text:?}"))
            })
        };
        seconds = next("hour")? * 3600.0 + next("minutes")? * 60.0 + next("seconds")?;
    }
    Ok((day_number, seconds - zone?))
}

/// Split `HH:MM:SS+01:00` into the clock and the zone offset in seconds.
fn split_zone(rest: &str) -> (&str, Result<f64, String>) {
    let rest = rest.trim();
    for suffix in ["utc", "z"] {
        if let Some(clock) = rest.strip_suffix(suffix) {
            return (clock.trim(), Ok(0.0));
        }
    }
    // A sign after the start of the clock (or a bare zone without a clock).
    let at = rest
        .char_indices()
        .skip(1)
        .find(|(_, c)| *c == '+' || *c == '-')
        .map(|(i, _)| i)
        .or_else(|| rest.starts_with(['+', '-']).then_some(0));
    let Some(at) = at else {
        return (rest, Ok(0.0));
    };
    let (clock, zone) = (rest[..at].trim(), &rest[at..]);
    let sign = if zone.starts_with('-') { -1.0 } else { 1.0 };
    let digits = zone[1..].trim().replace(':', "");
    let offset = match digits.len() {
        1 | 2 => digits.parse::<f64>().map(|h| h * 3600.0),
        3 | 4 => {
            let (h, m) = digits.split_at(digits.len() - 2);
            h.parse::<f64>()
                .and_then(|h| m.parse::<f64>().map(|m| h * 3600.0 + m * 60.0))
        }
        _ => return (clock, Err(format!("cannot read the time zone {zone:?}"))),
    };
    (
        clock,
        offset
            .map(|o| sign * o)
            .map_err(|_| format!("cannot read the time zone {zone:?}")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendars_round_trip() {
        for cal in [
            Calendar::Standard,
            Calendar::ProlepticGregorian,
            Calendar::Julian,
            Calendar::NoLeap,
            Calendar::AllLeap,
            Calendar::Day360,
        ] {
            for &(y, m, d) in &[
                (1, 1, 1),
                (1582, 10, 4),
                (1850, 1, 1),
                (2000, 2, 28),
                (2024, 12, 30),
                (-100, 3, 1),
            ] {
                let n = cal.day_number(y, m, d).unwrap();
                assert_eq!(cal.date(n), (y, m, d), "{cal}");
            }
        }
        let g = Calendar::ProlepticGregorian;
        assert_eq!(g.day_number(1970, 1, 1), Ok(0));
        assert_eq!(
            g.day_number(2000, 3, 1).unwrap() - g.day_number(2000, 2, 28).unwrap(),
            2
        );
        assert!(Calendar::NoLeap.day_number(2000, 2, 29).is_err());
        assert!(Calendar::Day360.day_number(2001, 2, 30).is_ok());
        // The standard calendar jumps from 1582-10-04 to 1582-10-15.
        let s = Calendar::Standard;
        assert_eq!(
            s.day_number(1582, 10, 15).unwrap() - s.day_number(1582, 10, 4).unwrap(),
            1
        );
        assert!(s.day_number(1582, 10, 10).is_err());
        assert_eq!(Calendar::parse(Some("365_day")), Ok(Calendar::NoLeap));
        assert_eq!(Calendar::parse(None), Ok(Calendar::Standard));
        assert!(Calendar::parse(Some("mayan")).is_err());
    }

    #[test]
    fn units_and_conversion() {
        let std = Calendar::Standard;
        let days = TimeUnits::parse("days since 2020-01-01", std).unwrap();
        let hours = TimeUnits::parse("hours since 1900-01-01 00:00:00", std).unwrap();
        // 2020-01-01 is 1,051,896 hours after 1900-01-01.
        assert_eq!(days.convert(0.0, &hours), Some(1_051_896.0));
        assert_eq!(days.convert(1.5, &hours), Some(1_051_932.0));
        assert_eq!(hours.convert(1_051_932.0, &days), Some(1.5));
        assert_eq!(days.format(1.5), "2020-01-02 12:00:00");
        assert_eq!(hours.format(1_051_896.0), "2020-01-01");

        let zoned = TimeUnits::parse("hours since 2020-01-01T06:00:00+06:00", std).unwrap();
        assert_eq!(zoned.convert(0.0, &days), Some(0.0));
        let z = TimeUnits::parse("seconds since 1970-1-1 0:0:0 UTC", std).unwrap();
        assert_eq!(z.format(86400.0 * 31.0), "1970-02-01");
        assert!(TimeUnits::parse("days after 2020-01-01", std).is_err());
        assert!(TimeUnits::parse("fortnights since 2020-01-01", std).is_err());

        let months = TimeUnits::parse("months since 2000-01", std).unwrap();
        assert_eq!(months.convert(1.0, &days), None);
        assert_eq!(days.convert(1.0, &months), None);

        let noleap = TimeUnits::parse("days since 2000-01-01", Calendar::NoLeap).unwrap();
        assert_eq!(days.convert(0.0, &noleap), None);
        let noleap_later = TimeUnits::parse("days since 2001-01-01", Calendar::NoLeap).unwrap();
        assert_eq!(noleap_later.convert(0.0, &noleap), Some(365.0));
    }
}
