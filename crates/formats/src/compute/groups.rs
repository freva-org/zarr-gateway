//! Time steps into groups: the whole range, years, seasons, months or days,
//! each period on its own or, for months and seasons, all years together
//! (a climatology). Also the weight of each step: its length from the time
//! bounds, so that a yearly mean of monthly data counts February less than
//! January.

use serde::{Deserialize, Serialize};

use crate::aggregate::cftime::{Calendar, TimeUnits};

/// Which steps a time mean puts together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Per {
    /// Every step of the range.
    All,
    Year,
    /// DJF, MAM, JJA, SON; December counts with the following January.
    Season,
    Month,
    Day,
}

impl Per {
    pub fn as_str(self) -> &'static str {
        match self {
            Per::All => "all",
            Per::Year => "year",
            Per::Season => "season",
            Per::Month => "month",
            Per::Day => "day",
        }
    }

    /// Whether all years together make sense for this period.
    pub fn has_climatology(self) -> bool {
        matches!(self, Per::Season | Per::Month)
    }
}

const SEASONS: [&str; 4] = ["DJF", "MAM", "JJA", "SON"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Warnings about incomplete periods beyond this many are only counted.
const MOST_WARNINGS: usize = 10;

/// A period covering less than this share of its length is incomplete.
const COMPLETE: f64 = 0.97;

/// The steps of a time mean, grouped.
#[derive(Clone, Debug)]
pub struct Groups {
    /// The group of each step.
    pub of_step: Vec<usize>,
    /// The weight of each step: its length in seconds, or 1 without bounds.
    pub weights: Vec<f64>,
    /// Per group, in the input's time units: the time (the middle of the
    /// group's period) and its bounds.
    pub time: Vec<f64>,
    pub bounds: Vec<[f64; 2]>,
    /// Per group, for a climatology: "Jan", "DJF".
    pub labels: Vec<String>,
    pub climatology: bool,
    /// Periods the steps do not cover in full.
    pub warnings: Vec<String>,
}

impl Groups {
    pub fn len(&self) -> usize {
        self.time.len()
    }

    pub fn is_empty(&self) -> bool {
        self.time.is_empty()
    }
}

/// A period of the calendar: what a step falls into.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Key {
    All,
    Year(i64),
    /// (year of its January, season 0..4)
    Season(i64, usize),
    Month(i64, u32),
    Day(i64, u32, u32),
}

impl Key {
    fn of(per: Per, (y, m, d): (i64, u32, u32)) -> Key {
        match per {
            Per::All => Key::All,
            Per::Year => Key::Year(y),
            Per::Season => {
                let (year, season) = match m {
                    12 => (y + 1, 0),
                    1 | 2 => (y, 0),
                    3..=5 => (y, 1),
                    6..=8 => (y, 2),
                    _ => (y, 3),
                };
                Key::Season(year, season)
            }
            Per::Month => Key::Month(y, m),
            Per::Day => Key::Day(y, m, d),
        }
    }

    /// The same period in every year: month or season only.
    fn every_year(self) -> usize {
        match self {
            Key::Season(_, s) => s,
            Key::Month(_, m) => m as usize - 1,
            _ => 0,
        }
    }

    /// Start and end of the period, seconds since the calendar's origin.
    fn span(self, calendar: Calendar) -> Option<(f64, f64)> {
        let s = |y: i64, m: u32, d: u32| calendar.seconds(y, m, d).ok();
        Some(match self {
            Key::All => return None,
            Key::Year(y) => (s(y, 1, 1)?, s(y + 1, 1, 1)?),
            Key::Season(y, 0) => (s(y - 1, 12, 1)?, s(y, 3, 1)?),
            Key::Season(y, n) => {
                let first = 3 * n as u32;
                let (ny, nm) = Calendar::next_month(y, first + 2);
                (s(y, first, 1)?, s(ny, nm, 1)?)
            }
            Key::Month(y, m) => {
                let (ny, nm) = Calendar::next_month(y, m);
                (s(y, m, 1)?, s(ny, nm, 1)?)
            }
            Key::Day(y, m, d) => {
                let start = s(y, m, d)?;
                (start, start + 86400.0)
            }
        })
    }

    fn label(self) -> String {
        match self {
            Key::All => "the range".to_string(),
            Key::Year(y) => format!("{y}"),
            Key::Season(y, 0) => format!("DJF {}/{y}", y - 1),
            Key::Season(y, n) => format!("{} {y}", SEASONS[n]),
            Key::Month(y, m) => format!("{y:04}-{m:02}"),
            Key::Day(y, m, d) => format!("{y:04}-{m:02}-{d:02}"),
        }
    }
}

/// Group the steps with time values `times` (increasing) and optional
/// `bounds`, in `units`.
pub fn group(
    per: Per,
    climatology: bool,
    units: &TimeUnits,
    times: &[f64],
    bounds: Option<&[[f64; 2]]>,
) -> Result<Groups, String> {
    if climatology && !per.has_climatology() {
        return Err(format!(
            "a climatology is for months or seasons, not per {}",
            per.as_str()
        ));
    }
    let Some(per_unit) = units.seconds_per_unit() else {
        return Err("time in months or years since a date cannot be grouped".to_string());
    };
    if times
        .windows(2)
        .any(|w| w[0] >= w[1] || w[0].is_nan() || w[1].is_nan())
    {
        return Err("the time steps do not increase".to_string());
    }
    let n = times.len();
    // Step lengths, from the bounds; without them, the usual spacing.
    let lengths: Vec<f64> = match bounds {
        Some(b) => b.iter().map(|[lo, hi]| (hi - lo) * per_unit).collect(),
        None => vec![spacing(times) * per_unit; n],
    };
    let mut warnings = Vec::new();
    let weights: Vec<f64> = if bounds.is_none() {
        vec![1.0; n]
    } else if lengths.iter().all(|l| l.is_finite() && *l > 0.0) {
        lengths.clone()
    } else {
        warnings.push(
            "some time bounds are missing or empty, so every step counts the same".to_string(),
        );
        vec![1.0; n]
    };
    // Where each step lies: the middle of its bounds, else its time.
    let centres: Vec<f64> = (0..n)
        .map(|i| bounds.map_or(times[i], |b| (b[i][0] + b[i][1]) / 2.0))
        .collect();
    let mut keys = Vec::with_capacity(n);
    for &c in &centres {
        let seconds = units
            .absolute(c)
            .ok_or_else(|| "time in months or years cannot be grouped".to_string())?;
        let day = (seconds / 86400.0).floor() as i64;
        keys.push(Key::of(per, units.calendar.date(day)));
    }
    let lo = |i: usize| bounds.map_or(times[i], |b| b[i][0]);
    let hi = |i: usize| bounds.map_or(times[i], |b| b[i][1]);

    // Periods (each year's month, ...) and how much of each the steps cover.
    let mut periods: Vec<(Key, f64)> = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        match periods.last_mut() {
            Some((k, covered)) if k == key => *covered += lengths[i],
            _ => periods.push((*key, lengths[i])),
        }
    }
    let mut incomplete: Vec<String> = Vec::new();
    for (key, covered) in &periods {
        let Some((start, end)) = key.span(units.calendar) else {
            continue;
        };
        let length = end - start;
        if covered.is_finite() && *covered > 0.0 && *covered < COMPLETE * length {
            let (unit, per) = if length <= 86400.0 {
                ("hours", 3600.0)
            } else {
                ("days", 86400.0)
            };
            incomplete.push(format!(
                "{} has data for {} of its {} {unit}",
                key.label(),
                round(covered / per),
                round(length / per)
            ));
        }
    }
    let more = incomplete.len().saturating_sub(MOST_WARNINGS);
    warnings.extend(incomplete.into_iter().take(MOST_WARNINGS));
    if more > 0 {
        warnings.push(format!("and {more} more periods with incomplete data"));
    }

    let (of_step, mut time, mut gbounds, mut labels);
    if climatology {
        // Every year's January together, in calendar order.
        let mut present: Vec<usize> = keys.iter().map(|k| k.every_year()).collect();
        present.sort_unstable();
        present.dedup();
        let index = |k: &Key| present.binary_search(&k.every_year()).unwrap_or(0);
        of_step = keys.iter().map(index).collect::<Vec<_>>();
        // The time of each group: the middle of its period in the first
        // year of the range (for DJF the one ending in it).
        let first_date = {
            let s = units.absolute(centres[0]).unwrap_or(0.0);
            units.calendar.date((s / 86400.0).floor() as i64)
        };
        let year = match keys[0] {
            Key::Season(y, _) => y,
            _ => first_date.0,
        };
        time = Vec::with_capacity(present.len());
        gbounds = vec![[f64::INFINITY, f64::NEG_INFINITY]; present.len()];
        labels = Vec::with_capacity(present.len());
        for &g in &present {
            let key = match per {
                Per::Season => Key::Season(year, g),
                _ => Key::Month(year, g as u32 + 1),
            };
            let (start, end) = key
                .span(units.calendar)
                .ok_or_else(|| "cannot place the climatology in the calendar".to_string())?;
            let middle = units
                .from_absolute((start + end) / 2.0)
                .ok_or_else(|| "time in months or years cannot be grouped".to_string())?;
            time.push(middle);
            labels.push(match per {
                Per::Season => SEASONS[g].to_string(),
                _ => MONTHS[g].to_string(),
            });
        }
        for (i, &g) in of_step.iter().enumerate() {
            gbounds[g][0] = gbounds[g][0].min(lo(i));
            gbounds[g][1] = gbounds[g][1].max(hi(i));
        }
    } else {
        let mut groups = Vec::with_capacity(n);
        let mut g = 0;
        for i in 0..n {
            if i > 0 && keys[i] != keys[i - 1] {
                g += 1;
            }
            groups.push(g);
        }
        of_step = groups;
        let count = of_step.last().map_or(0, |g| g + 1);
        gbounds = vec![[f64::INFINITY, f64::NEG_INFINITY]; count];
        for (i, &g) in of_step.iter().enumerate() {
            gbounds[g][0] = gbounds[g][0].min(lo(i));
            gbounds[g][1] = gbounds[g][1].max(hi(i));
        }
        time = gbounds.iter().map(|[a, b]| (a + b) / 2.0).collect();
        labels = Vec::new();
    }
    Ok(Groups {
        of_step,
        weights,
        time,
        bounds: gbounds,
        labels,
        climatology,
        warnings,
    })
}

/// The usual distance between steps (the median), or 0 for one step.
pub fn spacing(times: &[f64]) -> f64 {
    let mut steps: Vec<f64> = times.windows(2).map(|w| w[1] - w[0]).collect();
    if steps.is_empty() {
        return 0.0;
    }
    steps.sort_by(f64::total_cmp);
    steps[steps.len() / 2]
}

fn round(x: f64) -> String {
    if (x - x.round()).abs() < 0.05 {
        format!("{}", x.round())
    } else {
        format!("{x:.1}")
    }
}
