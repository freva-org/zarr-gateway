//! Computed datasets: means over time and over area of the variables of an
//! aggregate or a file, stored like an aggregate with their values in a data
//! file next to the document.
//!
//! A mean over time puts steps together like xarray's `resample` (every
//! year, season, month or day on its own) or `groupby` (a climatology: every
//! January together), and weights each step by its length from the time
//! bounds. A mean over area weights each cell by its area (see
//! [`weights`]). Both leave out missing values and rescale the weights to
//! what is left. With both, each step's area mean comes first, then the
//! mean over time.
//!
//! Everything happens in one pass over the data, one time chunk after the
//! other (several read at once), so memory holds one field of sums per
//! group being filled, not the data.

mod groups;
#[cfg(test)]
mod tests;
pub mod weights;

use std::collections::{BTreeSet, HashSet};
use std::io::Write;
use std::ops::Range;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use zarr_gateway_core::{Array, ByteOrder, DType, Dataset, Error, FillValue, Kind, Result};

pub use groups::{Groups, Per};

use crate::aggregate::cftime::{Calendar, TimeUnits};
use crate::aggregate::data::{copy_box, decoded_chunk, fill_element, read_array, to_f64s};
use crate::aggregate::{
    Aggregate, ArraySpec, Computed, DataSpec, EncodingSpec, FORMAT, InputFile, VERSION,
};

/// What to compute.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub variables: Vec<String>,
    /// A mean over time, per this period; `None`: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<Per>,
    /// Every year's month (or season) together.
    #[serde(default)]
    pub climatology: bool,
    /// A mean over the horizontal.
    #[serde(default)]
    pub area: bool,
    /// The first and last period to use: `1991`, `1991-06`, `1991-06-15`
    /// (whole years, months, days); either may be left open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<[Option<String>; 2]>,
}

/// A field (or block) of more than this many bytes as f64 is refused.
const MAX_BLOCK_BYTES: u64 = 1 << 30;
/// Sums kept while computing, at most.
const MAX_SUMS_BYTES: u64 = 4 << 30;
/// Arrays written as one chunk up to this size, in chunks of about
/// `CHUNK_BYTES` beyond.
const ONE_CHUNK_BYTES: u64 = 32 << 20;
const CHUNK_BYTES: u64 = 16 << 20;
/// Attributes that describe stored values, not the mean of them.
const PACKING_ATTRS: &[&str] = &[
    "scale_factor",
    "add_offset",
    "_FillValue",
    "missing_value",
    "valid_min",
    "valid_max",
    "valid_range",
    "_Unsigned",
    "actual_range",
];

fn text<'a>(attrs: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    attrs.get(key).and_then(Value::as_str)
}

/// The time steps a computation reads.
struct TimeAxis {
    dim: String,
    attrs: Map<String, Value>,
    units: TimeUnits,
    /// Every step.
    values: Vec<f64>,
    bounds: Option<TimeBounds>,
    /// The steps in the range.
    range: Range<usize>,
}

struct TimeBounds {
    name: String,
    /// Its second dimension, usually `bnds`.
    dim: String,
    attrs: Map<String, Value>,
    values: Vec<[f64; 2]>,
}

/// One variable to compute.
struct VarPlan {
    name: String,
    /// Whether its first dimension is time.
    timed: bool,
    /// Its other dimensions.
    rest_dims: Vec<String>,
    rest_shape: Vec<u64>,
    rest_chunks: Vec<u64>,
    /// For a mean over area: how many of the last dimensions it spans,
    /// their weights, and where they come from.
    area: Option<(usize, Vec<f64>, String)>,
}

impl VarPlan {
    fn field_len(&self) -> usize {
        self.rest_shape.iter().product::<u64>() as usize
    }

    /// The dimensions the result keeps besides time, and their sizes.
    fn kept(&self) -> (&[String], &[u64]) {
        let n = self.rest_dims.len() - self.area.as_ref().map_or(0, |a| a.0);
        (&self.rest_dims[..n], &self.rest_shape[..n])
    }
}

/// A checked request: what will be read and written.
pub struct Plan<'a> {
    dataset: &'a Dataset,
    request: Request,
    time: Option<TimeAxis>,
    groups: Option<Groups>,
    vars: Vec<VarPlan>,
    /// In words.
    pub description: String,
    pub warnings: Vec<String>,
    /// Time steps to read in all (1 for a variable without time), for
    /// progress.
    pub steps: usize,
    /// Data to read, uncompressed.
    pub bytes: u64,
}

/// The time dimension of `var`: one whose coordinate has units "... since ...".
fn time_dim_of(dataset: &Dataset, var: &Array) -> Option<String> {
    var.dims
        .iter()
        .find(|d| {
            dataset.arrays.get(*d).is_some_and(|c| {
                c.dims.len() == 1
                    && c.dims[0] == **d
                    && text(&c.attrs, "units").is_some_and(|u| u.contains(" since "))
            })
        })
        .cloned()
}

/// The variables that hold data: not coordinates, bounds, grid mappings or
/// cell measures of others.
pub fn data_variables(dataset: &Dataset) -> Vec<String> {
    let mut referenced: HashSet<&str> = HashSet::new();
    for a in dataset.arrays.values() {
        for key in ["bounds", "climatology"] {
            if let Some(b) = text(&a.attrs, key) {
                referenced.insert(b);
            }
        }
        if let Some(c) = text(&a.attrs, "coordinates") {
            referenced.extend(c.split_whitespace());
        }
        if let Some(g) = text(&a.attrs, "grid_mapping") {
            referenced.extend(crate::aggregate::grid_mapping_names(g));
        }
        if let Some(m) = text(&a.attrs, "cell_measures") {
            referenced.extend(m.split_whitespace().filter(|t| !t.ends_with(':')));
        }
    }
    dataset
        .arrays
        .values()
        .filter(|a| {
            !a.dims.is_empty()
                && !(a.dims.len() == 1 && a.dims[0] == a.name)
                && !referenced.contains(a.name.as_str())
                && matches!(a.dtype.kind, Kind::Float | Kind::Int | Kind::UInt)
        })
        .map(|a| a.name.clone())
        .collect()
}

/// What a dataset offers for computing, for the page.
#[derive(Clone, Debug, Serialize)]
pub struct Offer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<TimeOffer>,
    pub variables: Vec<VariableOffer>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TimeOffer {
    pub dim: String,
    pub steps: usize,
    pub first: String,
    pub last: String,
    pub calendar: String,
    /// The usual distance between steps, in seconds (0 for one step, or
    /// for time in months or years).
    pub step_seconds: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct VariableOffer {
    pub name: String,
    pub dims: Vec<String>,
    /// Whether it has the time dimension, first.
    pub time: bool,
    /// Where the weights of a mean over area would come from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    /// Why there is no mean over area.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area_problem: Option<String>,
    /// Bytes per time step (or in all, without time), uncompressed.
    pub step_bytes: u64,
}

/// What `dataset` offers for computing. Reads the time coordinate only.
pub fn offer(dataset: &Dataset) -> Offer {
    let mut time = None;
    let variables = data_variables(dataset)
        .into_iter()
        .filter_map(|name| {
            let var = dataset.arrays.get(&name)?;
            let tdim = time_dim_of(dataset, var).filter(|d| var.dims[0] == *d);
            if time.is_none()
                && let Some(d) = &tdim
            {
                time = time_offer(dataset, d);
            }
            let (area, area_problem) = match weights::detect(dataset, var) {
                Ok(d) => (Some(d.describe(dataset)), None),
                Err(e) => (None, Some(e)),
            };
            let cells: u64 = var.shape[usize::from(tdim.is_some())..].iter().product();
            Some(VariableOffer {
                name,
                dims: var.dims.clone(),
                time: tdim.is_some(),
                area,
                area_problem,
                step_bytes: cells * var.dtype.size as u64,
            })
        })
        .collect();
    Offer { time, variables }
}

fn time_offer(dataset: &Dataset, dim: &str) -> Option<TimeOffer> {
    let coord = dataset.arrays.get(dim)?;
    let calendar = Calendar::parse(text(&coord.attrs, "calendar")).ok()?;
    let units = TimeUnits::parse(text(&coord.attrs, "units")?, calendar).ok()?;
    let values = read_array(coord)
        .and_then(|raw| to_f64s(&raw, &coord.dtype.to_little()))
        .ok()?;
    Some(TimeOffer {
        dim: dim.to_string(),
        steps: values.len(),
        first: units.format(*values.first()?),
        last: units.format(*values.last()?),
        calendar: calendar.to_string(),
        step_seconds: groups::spacing(&values) * units.seconds_per_unit().unwrap_or(0.0),
    })
}

/// "1991", "1991-06", "1991-06-15", "1991-06-15 12:00": the start of that
/// period and the start of the next one, in seconds since the calendar's
/// origin. With a time of day, the period is that instant.
fn parse_when(text: &str, calendar: Calendar) -> std::result::Result<(f64, f64), String> {
    let bad = || format!("cannot read the date {text:?}; write 1991, 1991-06 or 1991-06-15");
    let text = text.trim();
    let (date, clock) = match text.find(['T', ' ']) {
        Some(i) => (&text[..i], Some(text[i + 1..].trim())),
        None => (text, None),
    };
    let parts: Vec<&str> = date.split('-').collect();
    let number = |p: &str| p.parse::<i64>().map_err(|_| bad());
    let year = number(parts.first().copied().unwrap_or(""))?;
    let at = |y: i64, m: u32, d: u32| calendar.seconds(y, m, d);
    match parts.len() {
        1 if clock.is_none() => Ok((at(year, 1, 1)?, at(year + 1, 1, 1)?)),
        2 if clock.is_none() => {
            let m = number(parts[1])? as u32;
            if !(1..=12).contains(&m) {
                return Err(bad());
            }
            let (ny, nm) = Calendar::next_month(year, m);
            Ok((at(year, m, 1)?, at(ny, nm, 1)?))
        }
        3 => {
            let (m, d) = (number(parts[1])? as u32, number(parts[2])? as u32);
            let start = at(year, m, d)?;
            match clock {
                None => Ok((start, start + 86400.0)),
                Some(clock) => {
                    let mut fields = clock.split(':');
                    let mut next = || -> std::result::Result<f64, String> {
                        fields
                            .next()
                            .map_or(Ok(0.0), |f| f.parse::<f64>().map_err(|_| bad()))
                    };
                    let seconds = next()? * 3600.0 + next()? * 60.0 + next()?;
                    Ok((start + seconds, start + seconds + 1e-3))
                }
            }
        }
        _ => Err(bad()),
    }
}

fn time_axis(
    dataset: &Dataset,
    dim: &str,
    range: Option<&[Option<String>; 2]>,
) -> std::result::Result<TimeAxis, String> {
    let coord = &dataset.arrays[dim];
    let calendar = Calendar::parse(text(&coord.attrs, "calendar"))?;
    let units = TimeUnits::parse(text(&coord.attrs, "units").unwrap_or(""), calendar)?;
    let read = |a: &Array| {
        read_array(a)
            .and_then(|raw| to_f64s(&raw, &a.dtype.to_little()))
            .map_err(|e| format!("cannot read {}: {e}", a.name))
    };
    let values = read(coord)?;
    let n = values.len();
    if n == 0 {
        return Err(format!("{dim} has no steps"));
    }
    let bounds = match text(&coord.attrs, "bounds").and_then(|b| dataset.arrays.get(b)) {
        Some(b) if b.shape == [n as u64, 2] && b.dims[0] == dim => {
            let v = read(b)?;
            Some(TimeBounds {
                name: b.name.clone(),
                dim: b.dims[1].clone(),
                attrs: b.attrs.clone(),
                values: v.chunks_exact(2).map(|p| [p[0], p[1]]).collect(),
            })
        }
        _ => None,
    };
    let mut selected = 0..n;
    if let Some([start, end]) = range
        && (start.is_some() || end.is_some())
    {
        if units.seconds_per_unit().is_none() {
            return Err("time in months or years since a date cannot be cut to a range".into());
        }
        let seconds: Vec<f64> = values
            .iter()
            .map(|v| units.absolute(*v).unwrap_or(f64::NAN))
            .collect();
        if seconds
            .windows(2)
            .any(|w| w[0] >= w[1] || w[0].is_nan() || w[1].is_nan())
        {
            return Err("the time steps do not increase".into());
        }
        let from = match start {
            Some(s) => parse_when(s, calendar)?.0,
            None => f64::NEG_INFINITY,
        };
        let to = match end {
            Some(e) => parse_when(e, calendar)?.1,
            None => f64::INFINITY,
        };
        let lo = seconds.partition_point(|s| *s < from);
        let hi = seconds.partition_point(|s| *s < to);
        if lo >= hi {
            return Err(format!(
                "no time step from {} to {}: the data runs from {} to {}",
                start.as_deref().unwrap_or("the start"),
                end.as_deref().unwrap_or("the end"),
                units.format(values[0]),
                units.format(values[n - 1])
            ));
        }
        selected = lo..hi;
    }
    Ok(TimeAxis {
        dim: dim.to_string(),
        attrs: coord.attrs.clone(),
        units,
        values,
        bounds,
        range: selected,
    })
}

/// Check `request` against `dataset` and work out what to read: every
/// problem found, or the plan.
pub fn plan<'a>(
    dataset: &'a Dataset,
    request: &Request,
) -> std::result::Result<Plan<'a>, Vec<String>> {
    let mut problems = Vec::new();
    if request.time.is_none() && !request.area {
        problems.push("ask for a mean over time, over area, or both".to_string());
    }
    if request.climatology && request.time.is_none() {
        problems.push("a climatology is a mean over time: give `time`".to_string());
    }
    if request.variables.is_empty() {
        problems.push("name the variables to compute".to_string());
    }
    let mut seen = HashSet::new();
    let mut vars: Vec<&Array> = Vec::new();
    for name in &request.variables {
        if !seen.insert(name) {
            continue;
        }
        match dataset.arrays.get(name) {
            None => problems.push(format!("{name}: no such variable")),
            Some(a) if !matches!(a.dtype.kind, Kind::Float | Kind::Int | Kind::UInt) => {
                problems.push(format!("{name}: not numeric"));
            }
            Some(a) if a.dims.is_empty() => problems.push(format!("{name}: a single value")),
            Some(a) => vars.push(a),
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }

    // The time axis: the same for every variable that has one.
    let wants_time = request.time.is_some()
        || request
            .range
            .as_ref()
            .is_some_and(|r| r.iter().any(Option::is_some));
    let mut tdim: Option<String> = None;
    let mut timed = Vec::new();
    for var in &vars {
        let d = time_dim_of(dataset, var);
        match (&d, &tdim) {
            (Some(d), Some(t)) if d != t => problems.push(format!(
                "{}: its time is {d}, but {t} for the others; compute them separately",
                var.name
            )),
            (Some(d), _) if var.dims[0] != *d => {
                problems.push(format!("{}: time must be its first dimension", var.name));
            }
            (Some(d), None) => tdim = Some(d.clone()),
            (None, _) if request.time.is_some() => {
                problems.push(format!("{}: has no time dimension", var.name));
            }
            _ => {}
        }
        timed.push(d.is_some());
    }
    let time = match &tdim {
        Some(d) if wants_time || request.area => {
            match time_axis(dataset, d, request.range.as_ref()) {
                Ok(axis) => Some(axis),
                Err(e) => {
                    problems.push(e);
                    None
                }
            }
        }
        _ => None,
    };
    let groups = match (&time, request.time) {
        (Some(axis), Some(per)) => {
            let r = axis.range.clone();
            let bounds = axis.bounds.as_ref().map(|b| &b.values[r.clone()]);
            match groups::group(
                per,
                request.climatology,
                &axis.units,
                &axis.values[r],
                bounds,
            ) {
                Ok(g) => Some(g),
                Err(e) => {
                    problems.push(e);
                    None
                }
            }
        }
        _ => None,
    };

    let mut plans = Vec::new();
    let mut bytes = 0u64;
    let mut steps = 0usize;
    let selected = time.as_ref().map_or(1, |t| t.range.len());
    for (var, &is_timed) in vars.iter().zip(&timed) {
        let skip = usize::from(is_timed);
        let mut plan = VarPlan {
            name: var.name.clone(),
            timed: is_timed,
            rest_dims: var.dims[skip..].to_vec(),
            rest_shape: var.shape[skip..].to_vec(),
            rest_chunks: var.chunks[skip..].to_vec(),
            area: None,
        };
        if request.area {
            match weights::detect(dataset, var) {
                Ok(d) if d.dims.len() > plan.rest_dims.len() => {
                    problems.push(format!("{}: its area includes its time", var.name));
                }
                Ok(d) => match weights::weights(dataset, var, &d) {
                    Ok(w) => plan.area = Some((d.dims.len(), w, d.describe(dataset))),
                    Err(e) => problems.push(format!("{}: {e}", var.name)),
                },
                Err(e) => problems.push(format!("{}: no mean over area: {e}", var.name)),
            }
        }
        let field = plan.field_len() as u64;
        let block = if is_timed { var.chunks[0] } else { 1 } * field * 8;
        if block > MAX_BLOCK_BYTES {
            problems.push(format!(
                "{}: one time chunk holds {} MiB of values, more than this gateway computes at once",
                var.name,
                block >> 20
            ));
        }
        if let (Some(g), None) = (&groups, &plan.area) {
            let sums = field * 16 * if g.climatology { g.len() as u64 } else { 1 };
            if sums > MAX_SUMS_BYTES {
                problems.push(format!(
                    "{}: its sums would take {} GiB, more than this gateway allows",
                    var.name,
                    sums >> 30
                ));
            }
        }
        let n = if is_timed { selected } else { 1 };
        steps += n;
        bytes += n as u64 * field * var.dtype.size as u64;
        plans.push(plan);
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut warnings = groups
        .as_ref()
        .map_or_else(Vec::new, |g| g.warnings.clone());
    if let (Some(_), Some(axis)) = (&groups, &time)
        && axis.bounds.is_none()
        && uneven(&axis.values[axis.range.clone()])
    {
        warnings.push(format!(
            "{} has no bounds, so every step counts the same, however long",
            axis.dim
        ));
    }
    let description = describe(request, &plans, time.as_ref());
    Ok(Plan {
        dataset,
        request: request.clone(),
        time,
        groups,
        vars: plans,
        description,
        warnings,
        steps,
        bytes,
    })
}

/// Whether the steps lie at different distances (months, say).
fn uneven(times: &[f64]) -> bool {
    let steps: Vec<f64> = times.windows(2).map(|w| w[1] - w[0]).collect();
    let (lo, hi) = steps.iter().fold((f64::INFINITY, 0.0_f64), |(lo, hi), s| {
        (lo.min(*s), hi.max(*s))
    });
    !steps.is_empty() && hi > lo * 1.01
}

fn describe(request: &Request, vars: &[VarPlan], time: Option<&TimeAxis>) -> String {
    let mut parts = Vec::new();
    if let Some(per) = request.time {
        parts.push(match (per, request.climatology) {
            (Per::All, _) => "over time".to_string(),
            (Per::Season, true) => "over time per season, all years together".to_string(),
            (Per::Month, true) => "over time per month, all years together".to_string(),
            (per, _) => format!("over time per {}", per.as_str()),
        });
    }
    if request.area {
        let dims: BTreeSet<String> = vars
            .iter()
            .filter_map(|v| {
                v.area
                    .as_ref()
                    .map(|(n, ..)| v.rest_dims[v.rest_dims.len() - n..].join(", "))
            })
            .collect();
        parts.push(format!(
            "over area ({})",
            dims.into_iter().collect::<Vec<_>>().join("; ")
        ));
    }
    let mut text = format!("mean {}", parts.join(" and "));
    if let Some(t) = time {
        let (lo, hi) = (t.range.start, t.range.end - 1);
        // Days are enough here; the dates carry the time of day.
        let day = |v: f64| {
            let text = t.units.format(v);
            text.split(' ').next().unwrap_or_default().to_string()
        };
        text.push_str(&format!(", {} to {}", day(t.values[lo]), day(t.values[hi])));
        if t.range.len() < t.values.len() {
            text.push_str(&format!(" ({} of {} steps)", t.range.len(), t.values.len()));
        }
    }
    text
}

/// How to turn stored values into the numbers to average.
struct Decode {
    dtype: DType,
    fill: Option<f64>,
    missing: Vec<f64>,
    scale: f64,
    offset: f64,
}

impl Decode {
    fn of(array: &Array) -> Self {
        let number = |v: &Value| v.as_f64();
        let list = |key: &str| -> Vec<f64> {
            match array.attrs.get(key) {
                Some(Value::Array(a)) => a.iter().filter_map(number).collect(),
                Some(v) => number(v).into_iter().collect(),
                None => Vec::new(),
            }
        };
        let first = |key: &str| list(key).first().copied();
        let mut dtype = array.dtype.to_little();
        let unsigned = matches!(
            array.attrs.get("_Unsigned"),
            Some(Value::String(s)) if s.eq_ignore_ascii_case("true")
        );
        if unsigned && dtype.kind == Kind::Int {
            dtype = DType::new(Kind::UInt, dtype.size, ByteOrder::Little);
        }
        let fill = match array.fill_value {
            FillValue::Float(f) if !f.is_nan() => Some(f),
            FillValue::Int(i) if unsigned => Some((i as u64 & mask(dtype.size)) as f64),
            FillValue::Int(i) => Some(i as f64),
            FillValue::UInt(u) => Some(u as f64),
            _ => None,
        };
        Decode {
            dtype,
            fill,
            missing: list("missing_value"),
            scale: first("scale_factor").unwrap_or(1.0),
            offset: first("add_offset").unwrap_or(0.0),
        }
    }

    fn packed(&self) -> bool {
        self.scale != 1.0 || self.offset != 0.0
    }

    /// Little-endian values as numbers, missing ones as NaN.
    fn values(&self, raw: &[u8]) -> Result<Vec<f64>> {
        let mut v = to_f64s(raw, &self.dtype)?;
        let float = self.dtype.kind == Kind::Float;
        let is = |x: f64, m: f64| x == m || (float && (x - m).abs() <= 1e-6 * m.abs());
        for x in &mut v {
            if x.is_nan()
                || self.fill.is_some_and(|f| is(*x, f))
                || self.missing.iter().any(|m| is(*x, *m))
            {
                *x = f64::NAN;
            } else {
                *x = *x * self.scale + self.offset;
            }
        }
        Ok(v)
    }
}

fn mask(size: usize) -> u64 {
    if size >= 8 {
        u64::MAX
    } else {
        (1u64 << (8 * size)) - 1
    }
}

/// The type results are stored in: float32 for float32 data and for small
/// packed integers, as CDO does, float64 otherwise.
fn output_dtype(array: &Array, decode: &Decode) -> DType {
    let small = matches!(array.dtype.kind, Kind::Int | Kind::UInt) && array.dtype.size <= 2;
    if (array.dtype.kind == Kind::Float && array.dtype.size == 4) || (decode.packed() && small) {
        DType::f4_le()
    } else {
        DType::f8_le()
    }
}

fn encode(values: &[f64], dtype: &DType) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * dtype.size);
    if dtype.size == 4 {
        for v in values {
            out.extend((*v as f32).to_le_bytes());
        }
    } else {
        for v in values {
            out.extend(v.to_le_bytes());
        }
    }
    out
}

/// Copy a box of `count` from `src` (shape `src_shape`, at `src_origin`)
/// into `dst` (shape `dst_shape`, at `dst_origin`): [`copy_box`] for f64.
fn copy_values(
    src: &[f64],
    src_shape: &[u64],
    src_origin: &[u64],
    dst: &mut [f64],
    dst_shape: &[u64],
    dst_origin: &[u64],
    count: &[u64],
) {
    let as_bytes = |v: &[f64]| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };
    let src = as_bytes(src);
    let mut out = as_bytes(dst);
    copy_box(
        &src, src_shape, src_origin, &mut out, dst_shape, dst_origin, count, 8,
    );
    for (d, b) in dst.iter_mut().zip(out.chunks_exact(8)) {
        *d = f64::from_le_bytes(b.try_into().unwrap());
    }
}

/// `field` (shape `shape`) cut into chunks of `chunks`, every chunk in
/// full (padded with NaN), the chunks in C order.
fn chunked(field: &[f64], shape: &[u64], chunks: &[u64]) -> Vec<f64> {
    if shape == chunks || shape.is_empty() {
        return field.to_vec();
    }
    let grid: Vec<u64> = shape
        .iter()
        .zip(chunks)
        .map(|(s, c)| s.div_ceil(*c))
        .collect();
    let len = chunks.iter().product::<u64>() as usize;
    let total: u64 = grid.iter().product();
    let mut out = Vec::with_capacity(total as usize * len);
    let mut idx = vec![0u64; grid.len()];
    for _ in 0..total {
        let origin: Vec<u64> = idx.iter().zip(chunks).map(|(i, c)| i * c).collect();
        let count: Vec<u64> = origin
            .iter()
            .zip(shape)
            .zip(chunks)
            .map(|((o, s), c)| (*c).min(s - o))
            .collect();
        let mut chunk = vec![f64::NAN; len];
        let zeros = vec![0; grid.len()];
        copy_values(field, shape, &origin, &mut chunk, chunks, &zeros, &count);
        out.extend(chunk);
        for d in (0..grid.len()).rev() {
            idx[d] += 1;
            if idx[d] < grid[d] {
                break;
            }
            idx[d] = 0;
        }
    }
    out
}

/// Chunks for an array written whole: one up to `ONE_CHUNK_BYTES`,
/// otherwise rows of about `CHUNK_BYTES`.
fn whole_chunks(shape: &[u64], size: usize) -> Vec<u64> {
    let mut chunks = shape.to_vec();
    let total = shape.iter().product::<u64>() * size as u64;
    if total > ONE_CHUNK_BYTES && !shape.is_empty() {
        let row = (total / shape[0].max(1)).max(1);
        chunks[0] = (CHUNK_BYTES / row).clamp(1, shape[0]);
    }
    chunks
}

/// Rows of `row_len` values, the last chunk of `chunk_rows` padded.
fn padded(mut values: Vec<f64>, rows: u64, chunk_rows: u64, row_len: usize) -> Vec<f64> {
    if chunk_rows == 0 {
        return values;
    }
    let total = rows.div_ceil(chunk_rows) * chunk_rows;
    values.resize(total as usize * row_len, f64::NAN);
    values
}

/// Where the values go: a file written from start to end.
struct DataFile {
    file: std::io::BufWriter<std::fs::File>,
    offset: u64,
}

impl DataFile {
    fn write(&mut self, bytes: &[u8]) -> Result<u64> {
        let at = self.offset;
        self.file.write_all(bytes)?;
        self.offset += bytes.len() as u64;
        Ok(at)
    }
}

/// Sums of values times weights, and of the weights where there were
/// values.
struct Sums {
    sum: Vec<f64>,
    weight: Vec<f64>,
}

impl Sums {
    fn new(n: usize) -> Self {
        Sums {
            sum: vec![0.0; n],
            weight: vec![0.0; n],
        }
    }

    fn add(&mut self, values: &[f64], w: f64) {
        for ((s, sw), v) in self.sum.iter_mut().zip(&mut self.weight).zip(values) {
            if !v.is_nan() {
                *s += v * w;
                *sw += w;
            }
        }
    }

    fn means(&self) -> Vec<f64> {
        self.sum
            .iter()
            .zip(&self.weight)
            .map(|(s, w)| if *w > 0.0 { s / w } else { f64::NAN })
            .collect()
    }

    fn clear(&mut self) {
        self.sum.fill(0.0);
        self.weight.fill(0.0);
    }
}

/// The area mean of each of the `kept` blocks of `field`, weighted by `w`.
fn area_means(field: &[f64], w: &[f64]) -> Vec<f64> {
    field
        .chunks_exact(w.len())
        .map(|cells| {
            let (mut s, mut sw) = (0.0, 0.0);
            for (x, wi) in cells.iter().zip(w) {
                if !x.is_nan() && *wi > 0.0 {
                    s += x * wi;
                    sw += wi;
                }
            }
            if sw > 0.0 { s / sw } else { f64::NAN }
        })
        .collect()
}

/// The values of time chunk `tc` of `array`: all its other chunks, as one
/// block of shape `[chunk steps, rest...]`, missing values as NaN.
fn read_block(array: &Array, tc: u64, decode: &Decode) -> Result<Vec<f64>> {
    let size = array.dtype.size;
    let ct = array.chunks[0];
    let mut shape = vec![ct];
    shape.extend(&array.shape[1..]);
    let len = shape.iter().product::<u64>() as usize;
    let mut raw = fill_element(array, ByteOrder::Little).repeat(len);
    let rest_grid: Vec<u64> = array.chunk_grid()[1..].to_vec();
    let total: u64 = rest_grid.iter().product();
    let mut rest = vec![0u64; rest_grid.len()];
    let zeros = vec![0u64; shape.len()];
    for _ in 0..total {
        let mut idx = vec![tc];
        idx.extend(&rest);
        if let Some(chunk) = decoded_chunk(array, &idx, ByteOrder::Little)? {
            let mut origin = vec![0u64];
            origin.extend(rest.iter().zip(&array.chunks[1..]).map(|(i, c)| i * c));
            let count: Vec<u64> = origin
                .iter()
                .zip(&shape)
                .zip(&array.chunks)
                .map(|((o, s), c)| (*c).min(s - o))
                .collect();
            copy_box(
                &chunk,
                &array.chunks,
                &zeros,
                &mut raw,
                &shape,
                &origin,
                &count,
                size,
            );
        }
        for d in (0..rest.len()).rev() {
            rest[d] += 1;
            if rest[d] < rest_grid[d] {
                break;
            }
            rest[d] = 0;
        }
    }
    decode.values(&raw)
}

/// Read the time chunks `chunks` of `array`, `threads` at a time, and hand
/// each block to `each` in order.
fn for_blocks(
    array: &Array,
    chunks: Range<u64>,
    decode: &Decode,
    threads: usize,
    mut each: impl FnMut(u64, &[f64]) -> Result<()>,
) -> Result<()> {
    let list: Vec<u64> = chunks.collect();
    for batch in list.chunks(threads.max(1)) {
        let blocks: Vec<Result<Vec<f64>>> = if batch.len() == 1 {
            vec![read_block(array, batch[0], decode)]
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = batch
                    .iter()
                    .map(|&tc| scope.spawn(move || read_block(array, tc, decode)))
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| Err(Error::other("a reading thread failed")))
                    })
                    .collect()
            })
        };
        for (&tc, block) in batch.iter().zip(blocks) {
            each(tc, &block?)?;
        }
    }
    Ok(())
}

/// The result of one variable: its array, and its data written.
fn compute_var(
    plan: &Plan,
    var: &VarPlan,
    out: &mut DataFile,
    reads: usize,
    progress: &mut dyn FnMut(usize),
) -> Result<ArraySpec> {
    let array = &plan.dataset.arrays[&var.name];
    let decode = Decode::of(array);
    let dtype = output_dtype(array, &decode);
    let field = var.field_len();
    let (kept_dims, kept_shape) = var.kept();
    let kept_len = kept_shape.iter().product::<u64>() as usize;
    let tdim = plan.time.as_ref().map(|t| t.dim.clone());

    if !var.timed {
        // No time: the whole array is one field.
        let raw = read_array(array)?;
        let values = decode.values(&raw)?;
        let (_, w, _) = var.area.as_ref().expect("planned with a mean over area");
        let means = area_means(&values, w);
        progress(1);
        let offset = out.write(&encode(&means, &dtype))?;
        return Ok(result_spec(
            array,
            plan,
            kept_dims.to_vec(),
            kept_shape.to_vec(),
            kept_shape.to_vec(),
            dtype,
            offset,
        ));
    }

    let axis = plan
        .time
        .as_ref()
        .expect("timed variables have a time axis");
    let range = axis.range.start as u64..axis.range.end as u64;
    let selected = (range.end - range.start) as usize;
    let ct = array.chunks[0];
    let chunks = range.start / ct..(range.end - 1) / ct + 1;
    let threads = reads
        .clamp(1, 64)
        .min(((2 * MAX_BLOCK_BYTES) / (ct * field as u64 * 8).max(1)).max(1) as usize);
    let mut dims = vec![tdim.clone().expect("a time dimension")];

    match (&plan.groups, &var.area) {
        // Mean over time per group, no mean over area: maps.
        (Some(groups), None) => {
            let mut chunk_shape = vec![1u64];
            chunk_shape.extend(&var.rest_chunks);
            let mut first: Option<u64> = None;
            let mut write = |out: &mut DataFile, means: Vec<f64>| -> Result<()> {
                let bytes = encode(&chunked(&means, &var.rest_shape, &var.rest_chunks), &dtype);
                let at = out.write(&bytes)?;
                first.get_or_insert(at);
                Ok(())
            };
            if groups.climatology {
                let mut sums: Vec<Sums> = (0..groups.len()).map(|_| Sums::new(field)).collect();
                for_blocks(array, chunks, &decode, threads, |tc, block| {
                    for s in range.start.max(tc * ct)..range.end.min((tc + 1) * ct) {
                        let i = (s - range.start) as usize;
                        let local = (s - tc * ct) as usize;
                        sums[groups.of_step[i]].add(
                            &block[local * field..(local + 1) * field],
                            groups.weights[i],
                        );
                        progress(1);
                    }
                    Ok(())
                })?;
                for s in &sums {
                    write(out, s.means())?;
                }
            } else {
                let mut sums = Sums::new(field);
                let mut current = 0usize;
                let mut pending: Vec<Vec<f64>> = Vec::new();
                for_blocks(array, chunks, &decode, threads, |tc, block| {
                    for s in range.start.max(tc * ct)..range.end.min((tc + 1) * ct) {
                        let i = (s - range.start) as usize;
                        let g = groups.of_step[i];
                        if g != current {
                            pending.push(sums.means());
                            sums.clear();
                            current = g;
                        }
                        let local = (s - tc * ct) as usize;
                        sums.add(
                            &block[local * field..(local + 1) * field],
                            groups.weights[i],
                        );
                        progress(1);
                    }
                    // Write finished groups as they come, so memory holds one.
                    for means in pending.drain(..) {
                        write(out, means)?;
                    }
                    Ok(())
                })?;
                write(out, sums.means())?;
            }
            dims.extend(var.rest_dims.iter().cloned());
            let mut shape = vec![groups.len() as u64];
            shape.extend(&var.rest_shape);
            Ok(result_spec(
                array,
                plan,
                dims,
                shape,
                chunk_shape,
                dtype,
                first.unwrap_or(out.offset),
            ))
        }
        // Mean over area, then perhaps over time: series.
        (groups, Some((_, w, _))) => {
            let n_out = groups.as_ref().map_or(selected, |g| g.len());
            let mut rows: Vec<f64> = if groups.is_some() {
                Vec::new()
            } else {
                Vec::with_capacity(n_out * kept_len)
            };
            let mut sums: Vec<Sums> = groups
                .as_ref()
                .map(|g| (0..g.len()).map(|_| Sums::new(kept_len)).collect())
                .unwrap_or_default();
            for_blocks(array, chunks, &decode, threads, |tc, block| {
                for s in range.start.max(tc * ct)..range.end.min((tc + 1) * ct) {
                    let i = (s - range.start) as usize;
                    let local = (s - tc * ct) as usize;
                    let means = area_means(&block[local * field..(local + 1) * field], w);
                    match groups {
                        Some(g) => sums[g.of_step[i]].add(&means, g.weights[i]),
                        None => rows.extend(means),
                    }
                    progress(1);
                }
                Ok(())
            })?;
            if groups.is_some() {
                rows = sums.iter().flat_map(|s| s.means()).collect();
            }
            dims.extend(kept_dims.iter().cloned());
            let mut shape = vec![n_out as u64];
            shape.extend(kept_shape);
            let chunks = whole_chunks(&shape, dtype.size);
            let values = padded(rows, n_out as u64, chunks[0], kept_len);
            let offset = out.write(&encode(&values, &dtype))?;
            Ok(result_spec(array, plan, dims, shape, chunks, dtype, offset))
        }
        (None, None) => Err(Error::other("nothing to compute")),
    }
}

/// The stored array of a result: the input's attributes, less what
/// described its packing, with what was done added to `cell_methods`.
fn result_spec(
    array: &Array,
    plan: &Plan,
    dims: Vec<String>,
    shape: Vec<u64>,
    chunks: Vec<u64>,
    dtype: DType,
    offset: u64,
) -> ArraySpec {
    let mut attrs = array.attrs.clone();
    for key in PACKING_ATTRS {
        attrs.remove(*key);
    }
    let area = plan.request.area;
    if area {
        attrs.remove("grid_mapping");
        attrs.remove("cell_measures");
    }
    let mut methods: Vec<String> = text(&attrs, "cell_methods")
        .map(|m| vec![m.to_string()])
        .unwrap_or_default();
    if area {
        methods.push("area: mean".to_string());
    }
    if let (Some(g), Some(t)) = (&plan.groups, &plan.time) {
        methods.push(if g.climatology {
            format!("{0}: mean within years {0}: mean over years", t.dim)
        } else {
            format!("{}: mean", t.dim)
        });
    }
    attrs.insert("cell_methods".into(), Value::from(methods.join(" ")));
    ArraySpec {
        name: array.name.clone(),
        dims,
        shape,
        chunks,
        dtype: dtype.zarr_v2(),
        fill_value: FillValue::Float(f64::NAN).to_json(),
        attrs,
        encoding: Some(EncodingSpec::from(&zarr_gateway_core::Encoding::raw())),
        data: DataSpec::Stored { offset },
    }
}

/// An array copied as it is (coordinates and the like).
fn copy_array(array: &Array, out: &mut DataFile) -> Result<ArraySpec> {
    let raw = read_array(array)?;
    let dtype = array.dtype.to_little();
    let chunks = whole_chunks(&array.shape, dtype.size);
    let mut bytes = raw;
    if let Some(&rows) = chunks.first() {
        let row = (array.shape[1..].iter().product::<u64>() as usize) * dtype.size;
        let total = array.shape[0].div_ceil(rows) * rows;
        bytes.resize(total as usize * row, 0);
    }
    let offset = out.write(&bytes)?;
    Ok(ArraySpec {
        name: array.name.clone(),
        dims: array.dims.clone(),
        shape: array.shape.clone(),
        chunks,
        dtype: dtype.zarr_v2(),
        fill_value: array.fill_value.to_json(),
        attrs: array.attrs.clone(),
        encoding: Some(EncodingSpec::from(&zarr_gateway_core::Encoding::raw())),
        data: DataSpec::Stored { offset },
    })
}

/// A time coordinate or its bounds, worked out.
fn time_spec(
    name: &str,
    dims: Vec<String>,
    shape: Vec<u64>,
    values: &[f64],
    attrs: Map<String, Value>,
    out: &mut DataFile,
) -> Result<ArraySpec> {
    let dtype = DType::f8_le();
    let chunks = whole_chunks(&shape, dtype.size);
    let row = shape[1..].iter().product::<u64>() as usize;
    let values = padded(values.to_vec(), shape[0], chunks[0], row);
    let offset = out.write(&encode(&values, &dtype))?;
    Ok(ArraySpec {
        name: name.to_string(),
        dims,
        shape,
        chunks,
        dtype: dtype.zarr_v2(),
        fill_value: FillValue::Float(f64::NAN).to_json(),
        attrs,
        encoding: Some(EncodingSpec::from(&zarr_gateway_core::Encoding::raw())),
        data: DataSpec::Stored { offset },
    })
}

/// The arrays the results refer to, besides time: their dimensions'
/// coordinates, the coordinates they name, and the bounds of those; grid
/// mappings and cell areas only without a mean over area.
fn companions(plan: &Plan, results: &[ArraySpec]) -> Vec<String> {
    let dataset = plan.dataset;
    let tdim = plan.time.as_ref().map(|t| t.dim.as_str());
    let mut wanted: Vec<String> = Vec::new();
    let add = |name: &str, wanted: &mut Vec<String>| {
        if !wanted.iter().any(|w| w == name) && !results.iter().any(|r| r.name == name) {
            wanted.push(name.to_string());
        }
    };
    for result in results {
        let kept: HashSet<&str> = result
            .dims
            .iter()
            .map(String::as_str)
            .filter(|d| Some(*d) != tdim)
            .collect();
        let fits = |a: &Array| {
            !a.dims.iter().any(|d| Some(d.as_str()) == tdim)
                && a.dims.iter().all(|d| kept.contains(d.as_str()))
        };
        for d in &kept {
            if let Some(c) = dataset.arrays.get(*d)
                && c.dims.len() == 1
            {
                add(d, &mut wanted);
            }
        }
        let source = &dataset.arrays[&result.name];
        let mut named: Vec<&str> = text(&source.attrs, "coordinates")
            .map(|c| c.split_whitespace().collect())
            .unwrap_or_default();
        if !plan.request.area {
            if let Some(g) = text(&source.attrs, "grid_mapping") {
                named.extend(crate::aggregate::grid_mapping_names(g));
            }
            if let Some(m) = text(&source.attrs, "cell_measures") {
                named.extend(m.split_whitespace().filter(|t| !t.ends_with(':')));
            }
        }
        for name in named {
            if let Some(a) = dataset.arrays.get(name)
                && fits(a)
            {
                add(name, &mut wanted);
            }
        }
    }
    // Bounds of what is copied: one more dimension (the vertices).
    let mut bounds = Vec::new();
    for name in &wanted {
        if let Some(b) = text(&dataset.arrays[name].attrs, "bounds")
            && let Some(a) = dataset.arrays.get(b)
            && !a.dims.iter().any(|d| Some(d.as_str()) == tdim)
        {
            bounds.push(b.to_string());
        }
    }
    for b in bounds {
        add(&b, &mut wanted);
    }
    wanted
}

/// Run `plan`, writing the values to `data` (through a temporary file), and
/// return the document describing the result. `files` are the input files
/// it was computed from, `source` names the aggregate or file.
pub fn compute(
    plan: &Plan,
    files: Vec<InputFile>,
    source: String,
    data: &Path,
    reads: usize,
    progress: &mut dyn FnMut(usize),
) -> Result<Aggregate> {
    let tmp = data.with_extension("data.tmp");
    let file = std::fs::File::create(&tmp)?;
    match compute_into(plan, files, source, data, file, reads, progress) {
        Ok(doc) => {
            std::fs::rename(&tmp, data)?;
            Ok(doc)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// [`compute`], writing the values to `file`, which the caller opened and
/// moves to `data` once this succeeds. For callers that read the inputs
/// with another identity than the one that may write next to `data`.
pub fn compute_into(
    plan: &Plan,
    files: Vec<InputFile>,
    source: String,
    data: &Path,
    file: std::fs::File,
    reads: usize,
    progress: &mut dyn FnMut(usize),
) -> Result<Aggregate> {
    let mut out = DataFile {
        file: std::io::BufWriter::with_capacity(1 << 20, file),
        offset: 0,
    };
    let result = (|| -> Result<Aggregate> {
        let mut results = Vec::new();
        for var in &plan.vars {
            results.push(compute_var(plan, var, &mut out, reads, progress)?);
        }
        let mut arrays = Vec::new();
        let mut dates = Vec::new();
        let mut labels = Vec::new();
        if let Some(axis) = &plan.time
            && results.iter().any(|r| r.dims.first() == Some(&axis.dim))
        {
            let mut attrs = axis.attrs.clone();
            attrs.remove("bounds");
            attrs.remove("climatology");
            let (values, bounds, bounds_name) = match &plan.groups {
                Some(g) => {
                    let name = if g.climatology {
                        "climatology_bnds".to_string()
                    } else {
                        axis.bounds
                            .as_ref()
                            .map_or_else(|| format!("{}_bnds", axis.dim), |b| b.name.clone())
                    };
                    labels = g.labels.clone();
                    (g.time.clone(), Some(g.bounds.clone()), name)
                }
                None => {
                    let r = axis.range.clone();
                    let bounds = axis.bounds.as_ref().map(|b| b.values[r.clone()].to_vec());
                    let name = axis
                        .bounds
                        .as_ref()
                        .map_or_else(String::new, |b| b.name.clone());
                    (axis.values[r].to_vec(), bounds, name)
                }
            };
            dates = values.iter().map(|v| axis.units.format(*v)).collect();
            let n = values.len() as u64;
            if bounds.is_some() {
                let key = if plan.groups.as_ref().is_some_and(|g| g.climatology) {
                    "climatology"
                } else {
                    "bounds"
                };
                attrs.insert(key.into(), Value::from(bounds_name.clone()));
            }
            arrays.push(time_spec(
                &axis.dim,
                vec![axis.dim.clone()],
                vec![n],
                &values,
                attrs,
                &mut out,
            )?);
            if let Some(bounds) = bounds {
                let flat: Vec<f64> = bounds.iter().flatten().copied().collect();
                let (bdim, battrs) = axis.bounds.as_ref().map_or_else(
                    || ("bnds".to_string(), Map::new()),
                    |b| (b.dim.clone(), b.attrs.clone()),
                );
                arrays.push(time_spec(
                    &bounds_name,
                    vec![axis.dim.clone(), bdim],
                    vec![n, 2],
                    &flat,
                    battrs,
                    &mut out,
                )?);
            }
        }
        for name in companions(plan, &results) {
            arrays.push(copy_array(&plan.dataset.arrays[&name], &mut out)?);
        }
        // A result names only coordinates that are there.
        let present: HashSet<String> = arrays
            .iter()
            .chain(&results)
            .map(|a| a.name.clone())
            .collect();
        for r in &mut results {
            if let Some(c) = text(&r.attrs, "coordinates") {
                let kept: Vec<&str> = c
                    .split_whitespace()
                    .filter(|n| present.contains(*n))
                    .collect();
                if kept.is_empty() {
                    r.attrs.remove("coordinates");
                } else {
                    let kept = kept.join(" ");
                    r.attrs.insert("coordinates".into(), Value::from(kept));
                }
            }
        }
        arrays.extend(results);
        let mut attrs = plan.dataset.attrs.clone();
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
        let line = format!("{now}: zarr-gateway: {} of {source}", plan.description);
        let history = match text(&attrs, "history") {
            Some(h) if !h.is_empty() => format!("{line}\n{h}"),
            _ => line,
        };
        attrs.insert("history".into(), Value::from(history));
        Ok(Aggregate {
            format: FORMAT.to_string(),
            version: VERSION,
            concat_dim: plan
                .time
                .as_ref()
                .map_or_else(|| "time".to_string(), |t| t.dim.clone()),
            attrs,
            files,
            arrays,
            warnings: plan.warnings.clone(),
            computed: Some(Computed {
                description: plan.description.clone(),
                source,
                data: data
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                request: serde_json::to_value(&plan.request).unwrap_or_default(),
                dates,
                labels,
            }),
        })
    })();
    let doc = result?;
    out.file
        .into_inner()
        .map_err(|e| Error::other(format!("writing the values for {}: {e}", data.display())))?
        .sync_all()?;
    Ok(doc)
}

impl Plan<'_> {
    /// The steps each variable reads along time, for finding the files: the
    /// variable and the range (`None` without time).
    pub fn reads(&self) -> Vec<(String, Option<Range<u64>>)> {
        let range = self
            .time
            .as_ref()
            .map(|t| t.range.start as u64..t.range.end as u64);
        self.vars
            .iter()
            .map(|v| (v.name.clone(), if v.timed { range.clone() } else { None }))
            .collect()
    }
}
