//! Aggregates: many netCDF/HDF5 files served as one Zarr store.
//!
//! Building an aggregate reads the header of every file and checks that they
//! fit together: joined along one dimension (time by default), variables
//! spread over files merged, and nothing missing, overlapping or
//! contradicting. Inputs that don't fit are reported file by file; there is
//! no outer join.
//!
//! The result is stored as a small JSON document: the input files with
//! their size, mtime and place on the joined axis, and the merged metadata
//! of every array. No byte ranges: those come from the input files' headers
//! when their chunks are first needed, so the document grows with the number
//! of files, not with the number of chunks.
//!
//! Joined arrays hand out a file's chunks unchanged where the aggregate's
//! chunks line up with them, and assemble chunks from decoded pieces where
//! they don't (files with 11 and 12 months, say).

pub mod cftime;
pub(crate) mod data;
mod source;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use zarr_gateway_core::{
    Array, ArraySource, DType, Dataset, Encoding, Error, Filter, Kind, Result,
};

use crate::file::FileIdentity;
use crate::kerchunk::{parse_dtype, parse_fill};
use crate::{Allow, Format};
use cftime::{Calendar, TimeUnits};
use data::{from_f64s, read_array, to_f64s, values_dtype};
use source::{FileArraySource, JoinedSource, Part, StoredSource, ValuesSource, same_decoding};
pub use source::{FileInputs, Inputs};

/// `format` of the stored document.
pub const FORMAT: &str = "zarr-gateway aggregate";
/// `version` of the stored document this code writes and reads.
pub const VERSION: u32 = 1;

/// Arrays without the joined dimension are compared value by value across
/// files up to this many bytes; larger ones by their metadata only.
pub const COMPARE_LIMIT: usize = 1 << 20;

/// Attributes that change what the values mean: they must be the same in
/// every file. Other attributes that differ are dropped.
const STRICT_ATTRS: &[&str] = &[
    "units",
    "calendar",
    "scale_factor",
    "add_offset",
    "_FillValue",
    "missing_value",
    "_Unsigned",
    "valid_min",
    "valid_max",
    "valid_range",
    "flag_values",
    "flag_masks",
    "flag_meanings",
];

/// The joined time axis is stored in chunks of at most this many steps.
const MAX_AXIS_CHUNK: u64 = 1 << 20;

/// How to join the files.
#[derive(Clone, Debug)]
pub struct Options {
    /// The dimension to join along.
    pub concat_dim: String,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            concat_dim: "time".to_string(),
        }
    }
}

/// Why the files cannot be joined; `file` is `None` for problems that
/// belong to no single file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub file: Option<PathBuf>,
    pub reason: String,
}

/// Most problems kept; the rest are only counted.
pub const MAX_PROBLEMS: usize = 1000;

/// Every problem found (the first `MAX_PROBLEMS`, and how many more).
#[derive(Clone, Debug, Default)]
pub struct Problems {
    pub list: Vec<Problem>,
    /// Found beyond `MAX_PROBLEMS`.
    pub more: usize,
}

impl Problems {
    /// One problem of no single file.
    pub fn one(reason: impl Into<String>) -> Self {
        let mut problems = Problems::default();
        problems.general(reason);
        problems
    }

    fn push(&mut self, problem: Problem) {
        if self.list.len() < MAX_PROBLEMS {
            self.list.push(problem);
        } else {
            self.more += 1;
        }
    }

    fn file(&mut self, path: &Path, reason: impl Into<String>) {
        self.push(Problem {
            file: Some(path.to_path_buf()),
            reason: reason.into(),
        });
    }

    fn general(&mut self, reason: impl Into<String>) {
        self.push(Problem {
            file: None,
            reason: reason.into(),
        });
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty() && self.more == 0
    }

    /// All problems found, kept or not.
    pub fn len(&self) -> usize {
        self.list.len() + self.more
    }

    /// `Err` with the problems so far, if there are any.
    fn check(&mut self) -> std::result::Result<(), Problems> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(std::mem::take(self))
        }
    }
}

impl fmt::Display for Problems {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const SHOWN: usize = 20;
        for (i, p) in self.list.iter().take(SHOWN).enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            match &p.file {
                Some(path) => write!(f, "{}: {}", path.display(), p.reason)?,
                None => write!(f, "{}", p.reason)?,
            }
        }
        if self.len() > SHOWN {
            write!(f, "\nand {} more", self.len() - SHOWN)?;
        }
        Ok(())
    }
}

impl std::error::Error for Problems {}

/// An input file as recorded in the aggregate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputFile {
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ns: i64,
    /// First step of this file on the joined axis.
    pub start: u64,
    /// Number of steps in this file.
    pub steps: u64,
}

impl InputFile {
    /// Whether the file on disk is still the one the aggregate was built from.
    pub fn matches(&self, identity: &FileIdentity) -> bool {
        identity.size == self.size && identity.mtime_ns == self.mtime_ns as i128
    }
}

/// The stored aggregate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Aggregate {
    pub format: String,
    pub version: u32,
    pub concat_dim: String,
    /// Global attributes identical in all files.
    pub attrs: Map<String, Value>,
    pub files: Vec<InputFile>,
    pub arrays: Vec<ArraySpec>,
    /// Attributes dropped and what the input readers skipped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// For a computed dataset (means over time or area): what was computed.
    /// Its values are in a data file next to the document (`Stored`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computed: Option<Computed>,
}

/// What a computed dataset holds and where it came from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Computed {
    /// In words: "mean over time per month, 1991-01-01 to 2020-12-31".
    pub description: String,
    /// The aggregate (`aggregate ID`) or file (`file PATH`) it was computed from.
    pub source: String,
    /// The name of its data file, next to the document.
    pub data: String,
    /// The request as the gateway read it.
    pub request: Value,
    /// The time axis of the result as dates, if it has one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dates: Vec<String>,
    /// For a climatology: the name of each step ("Jan", "DJF").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
}

/// One array of the aggregate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArraySpec {
    pub name: String,
    pub dims: Vec<String>,
    pub shape: Vec<u64>,
    pub chunks: Vec<u64>,
    /// Zarr v2 type string, e.g. `<f4`.
    pub dtype: String,
    /// Zarr v2 fill value.
    pub fill_value: Value,
    pub attrs: Map<String, Value>,
    /// The encoding chunks are advertised in; `None`: always decoded.
    pub encoding: Option<EncodingSpec>,
    pub data: DataSpec,
}

/// Where an array's chunks come from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum DataSpec {
    /// Values worked out while building (the joined axis, converted bounds):
    /// one list of runs per column, i.e. per element of the last dimension
    /// of a two-dimensional array.
    Values { columns: Vec<Vec<Run>> },
    /// As it is in one input file, where it is called `array` if that is
    /// not its name here (a scalar coordinate copied per variable).
    File {
        file: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        array: Option<String>,
    },
    /// Joined from these input files, at their places on the joined axis.
    Files { files: Vec<usize> },
    /// Computed: in the data file next to the document, from `offset` on,
    /// every chunk in full (edge chunks padded), uncompressed and
    /// little-endian, the chunks in C order.
    Stored { offset: u64 },
}

/// `count` values `start, start + step, start + 2 * step, ...`, stored as
/// `[start, step, count]`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run(pub f64, pub f64, pub u64);

/// Split `values` into runs that give back exactly the same numbers.
pub fn runs(values: &[f64]) -> Vec<Run> {
    let mut out: Vec<Run> = Vec::new();
    for &v in values {
        if let Some(Run(start, step, count)) = out.last_mut() {
            if *count == 1 {
                *step = v - *start;
                if *start + *step == v {
                    *count = 2;
                    continue;
                }
            } else if *start + *step * *count as f64 == v {
                *count += 1;
                continue;
            }
        }
        out.push(Run(v, 0.0, 1));
    }
    out
}

fn expand(runs: &[Run]) -> Vec<f64> {
    runs.iter()
        .flat_map(|&Run(start, step, count)| (0..count).map(move |i| start + step * i as f64))
        .collect()
}

/// A Zarr v2 encoding as stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncodingSpec {
    pub filters: Vec<FilterSpec>,
    pub compressor: Option<FilterSpec>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "id", rename_all = "snake_case")]
pub enum FilterSpec {
    Shuffle { elementsize: usize },
    Zlib { level: u32 },
    Fletcher32,
    Lz4,
    Zstd { level: i32 },
}

impl From<&Filter> for FilterSpec {
    fn from(f: &Filter) -> Self {
        match *f {
            Filter::Shuffle { elementsize } => FilterSpec::Shuffle { elementsize },
            Filter::Deflate { level } => FilterSpec::Zlib { level },
            Filter::Fletcher32 => FilterSpec::Fletcher32,
            Filter::Lz4 => FilterSpec::Lz4,
            Filter::Zstd { level } => FilterSpec::Zstd { level },
        }
    }
}

impl From<&FilterSpec> for Filter {
    fn from(f: &FilterSpec) -> Self {
        match *f {
            FilterSpec::Shuffle { elementsize } => Filter::Shuffle { elementsize },
            FilterSpec::Zlib { level } => Filter::Deflate { level },
            FilterSpec::Fletcher32 => Filter::Fletcher32,
            FilterSpec::Lz4 => Filter::Lz4,
            FilterSpec::Zstd { level } => Filter::Zstd { level },
        }
    }
}

impl From<&Encoding> for EncodingSpec {
    fn from(e: &Encoding) -> Self {
        EncodingSpec {
            filters: e.filters.iter().map(FilterSpec::from).collect(),
            compressor: e.compressor.as_ref().map(FilterSpec::from),
        }
    }
}

impl From<&EncodingSpec> for Encoding {
    fn from(e: &EncodingSpec) -> Self {
        Encoding {
            filters: e.filters.iter().map(Filter::from).collect(),
            compressor: e.compressor.as_ref().map(Filter::from),
        }
    }
}

/// Describe a file that may be joined: netCDF3, or netCDF4/HDF5.
pub fn open_input(path: &Path) -> Result<Dataset> {
    match crate::sniff(path)? {
        Some(Format::NetCdf3) => crate::netcdf3::open(path),
        Some(Format::Hdf5) => crate::hdf5_nc4::open(path),
        _ => Err(Error::unsupported(
            "not a netCDF or HDF5 file (GRIB files and kerchunk references cannot be joined yet)",
        )),
    }
}

/// A file read for building.
pub struct Input {
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ns: i64,
    pub dataset: Dataset,
}

impl Input {
    /// Open `path` if `allow` lets us.
    pub fn read(path: &Path, allow: &Allow) -> Result<Self> {
        let resolved = allow.resolve(path)?;
        let identity = FileIdentity::of(&resolved)?;
        Ok(Input {
            path: path.to_path_buf(),
            size: identity.size,
            mtime_ns: identity.mtime_ns as i64,
            dataset: source::open_input_retrying(&resolved)?,
        })
    }
}

/// What the checks need of one array of one file.
#[derive(Clone, Debug)]
struct ArrayInfo {
    dims: Vec<String>,
    shape: Vec<u64>,
    chunks: Vec<u64>,
    dtype: DType,
    /// In its Zarr form, where NaN equals NaN.
    fill: Value,
    attrs: Map<String, Value>,
    encoding: Option<Encoding>,
    /// SHA-256 of the values (little-endian), for arrays without the joined
    /// dimension of at most `COMPARE_LIMIT` bytes.
    fingerprint: Option<[u8; 32]>,
    /// The values with their units, for such arrays of at most 4 numbers:
    /// "10 m".
    shown: Option<String>,
}

/// The bounds of the joined coordinate in one file, as stored.
struct Bounds {
    name: String,
    /// Values per step, usually 2.
    width: usize,
    /// Row by row.
    values: Vec<f64>,
}

/// What the checks need of one file. Taken while the file is open, so that
/// a build keeps one file open at a time, whatever their number.
pub struct Summary {
    path: PathBuf,
    size: u64,
    mtime_ns: i64,
    attrs: Map<String, Value>,
    warnings: Vec<String>,
    arrays: indexmap::IndexMap<String, ArrayInfo>,
    /// Values of the joined coordinate, as stored.
    times: Vec<f64>,
    units: Option<String>,
    calendar: Option<String>,
    bounds: Option<Bounds>,
}

fn read_values(array: &Array) -> Result<Vec<f64>> {
    read_array(array).and_then(|raw| to_f64s(&raw, &array.dtype))
}

impl Summary {
    /// Summarise an opened file; `Err` says why it cannot be joined.
    pub fn of(input: &Input, dim: &str) -> std::result::Result<Self, String> {
        let arrays = &input.dataset.arrays;
        let coord = match arrays.get(dim) {
            None if arrays.values().any(|a| a.dims.iter().any(|d| d == dim)) => {
                return Err(format!("has no coordinate variable {dim}"));
            }
            None => return Err(format!("has no dimension {dim}")),
            Some(c) if c.dims.len() != 1 || c.dims[0] != dim => {
                return Err(format!(
                    "coordinate {dim} has dimensions {}, expected ({dim})",
                    dims_text(&c.dims)
                ));
            }
            Some(c) => c,
        };
        let times = read_values(coord).map_err(|e| format!("cannot read {dim}: {e}"))?;
        let bounds = match attr_str(&coord.attrs, "bounds")
            .or_else(|| attr_str(&coord.attrs, "climatology"))
            .and_then(|name| arrays.get(name))
        {
            None => None,
            Some(b) => match b.shape.as_slice() {
                [n, w] if *n == times.len() as u64 && b.dims[0] == dim => Some(Bounds {
                    name: b.name.clone(),
                    width: *w as usize,
                    values: read_values(b).map_err(|e| format!("cannot read {}: {e}", b.name))?,
                }),
                _ => {
                    return Err(format!(
                        "{}, the bounds of {dim}, has shape {:?}, expected [{}, n]",
                        b.name,
                        b.shape,
                        times.len()
                    ));
                }
            },
        };
        let mut infos = indexmap::IndexMap::new();
        for (name, a) in arrays {
            let small = a.dtype.size * a.shape.iter().product::<u64>() as usize <= COMPARE_LIMIT;
            let (fingerprint, shown) = if !a.dims.iter().any(|d| d == dim) && small {
                let raw = read_array(a).map_err(|e| format!("cannot read {name}: {e}"))?;
                let shown = if a.dtype.kind == Kind::Char {
                    (raw.len() <= 64).then(|| show_text(&raw))
                } else {
                    (a.shape.iter().product::<u64>() <= 4)
                        .then(|| to_f64s(&raw, &a.dtype).ok())
                        .flatten()
                        .map(|values| show_values(&values, attr_str(&a.attrs, "units")))
                };
                (Some(Sha256::digest(&raw).into()), shown)
            } else {
                (None, None)
            };
            infos.insert(
                name.clone(),
                ArrayInfo {
                    dims: a.dims.clone(),
                    shape: a.shape.clone(),
                    chunks: a.chunks.clone(),
                    dtype: a.dtype,
                    fill: a.fill_value.to_json(),
                    attrs: a.attrs.clone(),
                    encoding: a.source.native_encoding(),
                    fingerprint,
                    shown,
                },
            );
        }
        Ok(Summary {
            path: input.path.clone(),
            size: input.size,
            mtime_ns: input.mtime_ns,
            attrs: input.dataset.attrs.clone(),
            warnings: input.dataset.warnings.clone(),
            arrays: infos,
            times,
            units: attr_str(&coord.attrs, "units").map(str::to_string),
            calendar: attr_str(&coord.attrs, "calendar").map(str::to_string),
            bounds,
        })
    }
}

/// Read every file and join them, `reads` files at a time: each is
/// summarised and closed again before its thread opens the next. On a
/// network file system most of a file's time is waiting, so several at
/// once are faster. `progress` is called with the number of files read.
pub fn build(
    files: &[PathBuf],
    options: &Options,
    allow: &Allow,
    reads: usize,
    progress: &(dyn Fn(usize) + Sync),
) -> std::result::Result<Aggregate, Problems> {
    let mut problems = Problems::default();
    if files.is_empty() {
        problems.general("no files given");
        return Err(problems);
    }
    let mut sorted: Vec<&PathBuf> = files.iter().collect();
    sorted.sort();
    for pair in sorted.windows(2) {
        if pair[0] == pair[1] {
            problems.file(pair[0], "listed more than once");
        }
    }
    sorted.dedup();
    // Results by position, so the join sees the files in path order
    // whichever thread read them.
    let results: Vec<parking_lot::Mutex<Option<std::result::Result<Summary, String>>>> = sorted
        .iter()
        .map(|_| parking_lot::Mutex::new(None))
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..reads.clamp(1, sorted.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(path) = sorted.get(i) else { break };
                    let started = std::time::Instant::now();
                    let summary = Input::read(path, allow)
                        .map_err(|e| e.to_string())
                        .and_then(|input| Summary::of(&input, &options.concat_dim));
                    let ms = started.elapsed().as_secs_f64() * 1000.0;
                    match &summary {
                        Ok(_) => tracing::debug!("read {} in {ms:.0} ms", path.display()),
                        Err(reason) => {
                            tracing::debug!("{}: {reason} (after {ms:.0} ms)", path.display())
                        }
                    }
                    *results[i].lock() = Some(summary);
                    progress(done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1);
                }
            });
        }
    });
    let mut summaries = Vec::with_capacity(sorted.len());
    for (path, result) in sorted.iter().zip(results) {
        match result.into_inner() {
            Some(Ok(summary)) => summaries.push(summary),
            Some(Err(reason)) => problems.file(path, reason),
            None => problems.file(path, "was not read"),
        }
    }
    problems.check()?;
    join(summaries, options)
}

/// Join already opened inputs (sorted by path, as [`build`] does).
pub fn build_from(
    inputs: Vec<Input>,
    options: &Options,
) -> std::result::Result<Aggregate, Problems> {
    let mut problems = Problems::default();
    let mut summaries = Vec::with_capacity(inputs.len());
    for input in inputs {
        match Summary::of(&input, &options.concat_dim) {
            Ok(summary) => summaries.push(summary),
            Err(reason) => problems.file(&input.path, reason),
        }
    }
    problems.check()?;
    join(summaries, options)
}

fn attr_str<'a>(attrs: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    attrs.get(key).and_then(Value::as_str)
}

fn dims_text(dims: &[String]) -> String {
    format!("({})", dims.join(", "))
}

/// At most three items, then how many more.
fn some_of(items: &[String]) -> String {
    match items.len() {
        0..=3 => items.join(", "),
        n => format!("{} and {} more", items[..3].join(", "), n - 3),
    }
}

/// Whether two worked-out values are the same, allowing for the rounding
/// of a unit conversion.
fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0)
}

/// Steps `first..=last` of a pair of files, counted.
#[derive(Clone, Copy)]
struct Clash {
    count: u64,
    first: u64,
    last: u64,
}

/// Count `p` into the clash of files `pair`.
fn clash(
    clashes: &mut std::collections::BTreeMap<(usize, usize), Clash>,
    pair: (usize, usize),
    p: u64,
) {
    clashes
        .entry(pair)
        .and_modify(|c| {
            c.count += 1;
            c.last = p;
        })
        .or_insert(Clash {
            count: 1,
            first: p,
            last: p,
        });
}

/// "10 m", or "[1, 2] m": a few values with their units.
fn show_values(values: &[f64], units: Option<&str>) -> String {
    let shown = match values {
        [v] => v.to_string(),
        _ => format!(
            "[{}]",
            values
                .iter()
                .map(f64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    match units {
        Some(u) if !u.is_empty() && u != "1" => format!("{shown} {u}"),
        _ => shown,
    }
}

/// Characters as text in quotes: `"x"`, `"\0"` for an unset netCDF char.
fn show_text(bytes: &[u8]) -> String {
    let text: String = bytes
        .iter()
        .map(|&b| match b {
            0 => "\\0".to_string(),
            b'"' => "\\\"".to_string(),
            32..=126 => (b as char).to_string(),
            _ => format!("\\x{b:02x}"),
        })
        .collect();
    format!("\"{text}\"")
}

/// The variables named by a `grid_mapping` attribute: `rotated_pole`, or
/// `crs` in the extended form `crs: lat lon crs2: x y`.
pub(crate) fn grid_mapping_names(value: &str) -> Vec<&str> {
    let tokens: Vec<&str> = value.split_whitespace().collect();
    if tokens.iter().any(|t| t.ends_with(':')) {
        tokens.iter().filter_map(|t| t.strip_suffix(':')).collect()
    } else {
        tokens
    }
}

/// Attributes of a grid mapping that describe it rather than define it:
/// files may differ in them (they are dropped then, with a warning).
const DESCRIPTIVE_ATTRS: &[&str] = &[
    "long_name",
    "comment",
    "description",
    "references",
    "note",
    "history",
];

/// Why `a` (called `label`) is not `b` of `other`, with values if few.
fn differs(label: &str, name: &str, a: &ArrayInfo, b: &ArrayInfo, other: &Path) -> String {
    match (&a.shown, &b.shown) {
        (Some(x), Some(y)) if x != y => format!("{label} is {x}, but {y} in {}", other.display()),
        _ => format!("{label} differs from {name} in {}", other.display()),
    }
}

/// Whether two arrays without the joined dimension hold the same.
fn same_static(a: &ArrayInfo, b: &ArrayInfo) -> bool {
    a.dims == b.dims
        && a.shape == b.shape
        && (a.dtype.kind, a.dtype.size) == (b.dtype.kind, b.dtype.size)
        && a.fill == b.fill
        && STRICT_ATTRS
            .iter()
            .all(|k| a.attrs.get(*k) == b.attrs.get(*k))
        && a.fingerprint == b.fingerprint
}

/// The names in a `coordinates` attribute.
fn coordinates(attrs: &Map<String, Value>) -> std::str::SplitWhitespace<'_> {
    attr_str(attrs, "coordinates")
        .unwrap_or("")
        .split_whitespace()
}

/// Scalar coordinates the variables disagree on, like CMOR's `height` (2 m
/// for `tas`, 10 m for `sfcWind`) or `plev`: each variable using one gets a
/// copy of its own, `height_tas`, `height_sfcWind`.
#[derive(Default)]
struct Split {
    /// Per replaced coordinate: (copy, variable, file it is taken from).
    copies: indexmap::IndexMap<String, Vec<(String, String, usize)>>,
    /// Per variable: coordinate -> its copy.
    renamed: HashMap<String, HashMap<String, String>>,
    /// Coordinates the files of one variable disagree on, reported already.
    reported: HashSet<String>,
}

impl Split {
    /// Point the `coordinates` of array `name` at its copies, and drop
    /// replaced coordinates it has no copy of.
    fn rewrite(&self, name: &str, attrs: &mut Map<String, Value>) {
        let Some(old) = attr_str(attrs, "coordinates") else {
            return;
        };
        let renamed = self.renamed.get(name);
        let new: Vec<&str> = old
            .split_whitespace()
            .filter_map(|c| match renamed.and_then(|r| r.get(c)) {
                Some(copy) => Some(copy.as_str()),
                None if self.copies.contains_key(c) => None,
                None => Some(c),
            })
            .collect();
        if new.is_empty() {
            attrs.remove("coordinates");
        } else {
            attrs.insert("coordinates".into(), Value::String(new.join(" ")));
        }
    }
}

/// Find the scalar coordinates to copy per variable. The files of one
/// variable must agree on them; where they don't, that is a problem.
fn split_scalars(
    summaries: &[Summary],
    names: &[String],
    holders: &HashMap<String, Vec<usize>>,
    skip: &[&str],
    problems: &mut Problems,
) -> Split {
    // Which variables use which scalar coordinates, in the order of `names`.
    let mut users: indexmap::IndexMap<String, Vec<&String>> = indexmap::IndexMap::new();
    for v in names {
        if skip.contains(&v.as_str()) {
            continue;
        }
        let mut used: Vec<&str> = Vec::new();
        for &i in &holders[v] {
            let arrays = &summaries[i].arrays;
            for c in coordinates(&arrays[v].attrs) {
                if c != v && arrays.get(c).is_some_and(|a| a.shape.is_empty()) && !used.contains(&c)
                {
                    used.push(c);
                }
            }
        }
        for c in used {
            users.entry(c.to_string()).or_default().push(v);
        }
    }
    let mut split = Split::default();
    let mut taken: HashSet<String> = names.iter().cloned().collect();
    for (c, vars) in &users {
        // Per variable: the file its copy would come from.
        let mut sources: Vec<(&String, usize)> = Vec::new();
        for &v in vars {
            let mut source: Option<usize> = None;
            for &i in &holders[v] {
                let s = &summaries[i];
                let Some(a) = s.arrays.get(c.as_str()) else {
                    continue;
                };
                if !coordinates(&s.arrays[v].attrs).any(|x| x == c) {
                    continue;
                }
                match source {
                    None => source = Some(i),
                    Some(r) if !same_static(a, &summaries[r].arrays[c.as_str()]) => {
                        let b = &summaries[r].arrays[c.as_str()];
                        split.reported.insert(c.clone());
                        problems.file(
                            &s.path,
                            differs(&format!("{c} of {v}"), c, a, b, &summaries[r].path),
                        );
                    }
                    Some(_) => {}
                }
            }
            if let Some(r) = source {
                sources.push((v, r));
            }
        }
        let Some(&(_, first)) = sources.first() else {
            continue;
        };
        if split.reported.contains(c) {
            continue;
        }
        let a0 = &summaries[first].arrays[c.as_str()];
        if sources
            .iter()
            .all(|&(_, r)| same_static(&summaries[r].arrays[c.as_str()], a0))
        {
            continue;
        }
        for (v, r) in sources {
            let mut copy = format!("{c}_{v}");
            let mut n = 2;
            while taken.contains(&copy) {
                copy = format!("{c}_{v}_{n}");
                n += 1;
            }
            taken.insert(copy.clone());
            split
                .copies
                .entry(c.clone())
                .or_default()
                .push((copy.clone(), v.clone(), r));
            split
                .renamed
                .entry(v.clone())
                .or_default()
                .insert(c.clone(), copy);
        }
    }
    split
}

/// Join file summaries (sorted by path).
fn join(summaries: Vec<Summary>, options: &Options) -> std::result::Result<Aggregate, Problems> {
    let dim = options.concat_dim.as_str();
    let mut problems = Problems::default();
    if summaries.is_empty() {
        problems.general("no files given");
        return Err(problems);
    }
    let first = &summaries[0];

    // Units: the first file's. Converted only where files differ.
    let units_of = |s: &Summary| (s.units.clone(), s.calendar.clone());
    let (units0, calendar0) = units_of(first);
    let same_units = summaries
        .iter()
        .all(|s| units_of(s) == (units0.clone(), calendar0.clone()));
    let parse = |units: &Option<String>,
                 calendar: &Option<String>|
     -> std::result::Result<TimeUnits, String> {
        let calendar = Calendar::parse(calendar.as_deref())?;
        let units = units.as_deref().ok_or("has no units")?;
        TimeUnits::parse(units, calendar)
    };
    let target = units0
        .as_ref()
        .and_then(|_| parse(&units0, &calendar0).ok());
    // Per file: its own units, and its times in the aggregate's units.
    let mut own_units: Vec<Option<TimeUnits>> = Vec::with_capacity(summaries.len());
    let mut times: Vec<Vec<f64>> = Vec::with_capacity(summaries.len());
    for s in &summaries {
        let (units, calendar) = units_of(s);
        let own = parse(&units, &calendar).ok();
        if same_units {
            times.push(s.times.clone());
            own_units.push(own);
            continue;
        }
        let (Some(target), Some(own)) = (&target, own) else {
            let shown = |u: &Option<String>| u.clone().unwrap_or_else(|| "no units".into());
            problems.file(
                &s.path,
                format!(
                    "{dim} is in {}, {} in {}; these cannot be converted",
                    shown(&units),
                    shown(&units0),
                    first.path.display()
                ),
            );
            times.push(Vec::new());
            own_units.push(None);
            continue;
        };
        if own.calendar != target.calendar {
            problems.file(
                &s.path,
                format!(
                    "calendar {}, but {} in {}",
                    own.calendar,
                    target.calendar,
                    first.path.display()
                ),
            );
        }
        match s
            .times
            .iter()
            .map(|&v| own.convert(v, target))
            .collect::<Option<Vec<f64>>>()
        {
            Some(values) => times.push(values),
            None => {
                problems.file(
                    &s.path,
                    format!(
                        "{dim} in {} cannot be converted to {} (months and years have no fixed length)",
                        units.unwrap_or_default(),
                        units0.clone().unwrap_or_default()
                    ),
                );
                times.push(Vec::new());
            }
        }
        own_units.push(Some(own));
    }
    problems.check()?;
    let show = |v: f64| match &target {
        Some(t) => t.format(v),
        None => format!("{v}"),
    };
    for (s, t) in summaries.iter().zip(&times) {
        if let Some(v) = t.iter().find(|v| !v.is_finite()) {
            problems.file(&s.path, format!("{dim} has the value {v}"));
        } else if let Some(w) = t.windows(2).find(|w| w[1] <= w[0]) {
            problems.file(
                &s.path,
                format!(
                    "{dim} is not increasing: {} follows {}",
                    show(w[1]),
                    show(w[0])
                ),
            );
        }
    }
    problems.check()?;

    // The joined axis and where each file's steps go.
    let mut axis: Vec<f64> = times.iter().flatten().copied().collect();
    axis.sort_by(f64::total_cmp);
    axis.dedup();
    let place = |v: f64| axis.binary_search_by(|a| a.total_cmp(&v)).unwrap_or(0) as u64;
    let positions: Vec<Vec<u64>> = times
        .iter()
        .map(|t| t.iter().map(|&v| place(v)).collect())
        .collect();
    let span = |first: u64, last: u64| {
        if first == last {
            show(axis[first as usize])
        } else {
            format!(
                "{} to {}",
                show(axis[first as usize]),
                show(axis[last as usize])
            )
        }
    };

    // Which arrays there are, in the order they are first seen.
    let mut names: Vec<String> = Vec::new();
    let mut holders: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, s) in summaries.iter().enumerate() {
        for name in s.arrays.keys() {
            let h = holders.entry(name.clone()).or_default();
            if h.is_empty() {
                names.push(name.clone());
            }
            h.push(i);
        }
    }
    // The bounds of the joined coordinate belong to the axis: one value per
    // step, from whichever files have it.
    let bounds_name = summaries
        .iter()
        .find_map(|s| s.bounds.as_ref().map(|b| b.name.clone()));
    let joined = |name: &str| -> bool {
        let h = holders[name][0];
        summaries[h].arrays[name].dims.iter().any(|d| d == dim)
    };

    // Every joined variable covers every step exactly once.
    let mut gap_files: HashSet<usize> = HashSet::new();
    for name in &names {
        if name == dim || Some(name) == bounds_name.as_ref() || !joined(name) {
            continue;
        }
        let mut covered: Vec<Option<usize>> = vec![None; axis.len()];
        let mut clashes = std::collections::BTreeMap::new();
        for &i in &holders[name] {
            for &p in &positions[i] {
                match covered[p as usize] {
                    Some(other) => clash(&mut clashes, (i, other), p),
                    None => covered[p as usize] = Some(i),
                }
            }
        }
        for ((i, other), c) in clashes {
            let what = if c.count == 1 {
                format!("1 step of {name} ({})", span(c.first, c.last))
            } else if c.count == positions[i].len() as u64 {
                format!(
                    "all {} steps of {name} ({})",
                    c.count,
                    span(c.first, c.last)
                )
            } else {
                format!("{} steps of {name} ({})", c.count, span(c.first, c.last))
            };
            let verb = if c.count == 1 { "is" } else { "are" };
            problems.file(
                &summaries[i].path,
                format!("{what} {verb} also in {}", summaries[other].path.display()),
            );
        }
        let missing: Vec<u64> = (0..axis.len() as u64)
            .filter(|&p| covered[p as usize].is_none())
            .collect();
        if missing.is_empty() {
            continue;
        }
        // Blame the file whose range the gap lies in, if there is one.
        let mut by_file: Vec<(Option<usize>, Vec<String>)> = Vec::new();
        for p in missing {
            let owner = holders[name].iter().copied().find(|&i| {
                let ps = &positions[i];
                !ps.is_empty() && ps[0] < p && p < ps[ps.len() - 1]
            });
            let step = show(axis[p as usize]);
            match by_file.iter_mut().find(|(o, _)| *o == owner) {
                Some((_, steps)) if steps.len() < 4 => steps.push(step),
                Some((_, steps)) => steps.push(String::new()),
                None => by_file.push((owner, vec![step])),
            }
        }
        for (owner, steps) in by_file {
            let named: Vec<String> = steps.iter().filter(|s| !s.is_empty()).cloned().collect();
            let listed = if steps.len() > named.len() {
                format!("{} and {} more", named[..3].join(", "), steps.len() - 3)
            } else {
                some_of(&named)
            };
            match owner {
                Some(i) => {
                    gap_files.insert(i);
                    problems.file(
                        &summaries[i].path,
                        format!("has no {name} for {listed}, which other files have"),
                    );
                }
                None => problems.general(format!(
                    "no file has {name} for {listed}, which other files have"
                )),
            }
        }
    }
    // Each file's steps are consecutive on the joined axis.
    for (i, ps) in positions.iter().enumerate() {
        if gap_files.contains(&i) {
            continue;
        }
        if let Some(w) = ps.windows(2).find(|w| w[1] != w[0] + 1) {
            problems.file(
                &summaries[i].path,
                format!(
                    "its {dim} steps are not consecutive: {} from another file lies between {} and {}",
                    show(axis[w[0] as usize + 1]),
                    show(axis[w[0] as usize]),
                    show(axis[w[1] as usize])
                ),
            );
        }
    }
    problems.check()?;

    let mut warnings: Vec<String> = Vec::new();
    let mut seen_warnings: HashSet<String> = HashSet::new();
    for s in &summaries {
        for w in &s.warnings {
            if seen_warnings.insert(w.clone()) {
                warnings.push(format!("{}: {w}", s.path.display()));
            }
        }
    }

    let skip: Vec<&str> = std::iter::once(dim).chain(bounds_name.as_deref()).collect();
    let split = split_scalars(&summaries, &names, &holders, &skip, &mut problems);
    // Grid mappings (CF 5.6) hold no data: their attributes are the grid.
    let mut mappings: HashSet<&str> = HashSet::new();
    for s in &summaries {
        for (name, a) in &s.arrays {
            if a.attrs.contains_key("grid_mapping_name") {
                mappings.insert(name);
            }
            if let Some(value) = attr_str(&a.attrs, "grid_mapping") {
                mappings.extend(grid_mapping_names(value));
            }
        }
    }

    let mut arrays: Vec<ArraySpec> = Vec::new();
    for name in &names {
        let hs = &holders[name];
        let h0 = hs[0];
        let a0 = &summaries[h0].arrays[name];
        let path0 = &summaries[h0].path;

        if let Some(copies) = split.copies.get(name) {
            for (copy, _, r) in copies {
                let a = &summaries[*r].arrays[name];
                arrays.push(ArraySpec {
                    name: copy.clone(),
                    dims: a.dims.clone(),
                    shape: a.shape.clone(),
                    chunks: a.chunks.clone(),
                    dtype: a.dtype.zarr_v2(),
                    fill_value: a.fill.clone(),
                    attrs: a.attrs.clone(),
                    encoding: a.encoding.as_ref().map(EncodingSpec::from),
                    data: DataSpec::File {
                        file: *r,
                        array: Some(name.clone()),
                    },
                });
            }
            continue;
        }
        if split.reported.contains(name) {
            continue;
        }

        if name == dim {
            arrays.push(values_spec(
                name,
                a0,
                &[axis.clone()],
                vec![axis.len() as u64],
            ));
            continue;
        }
        if Some(name) == bounds_name.as_ref() {
            match joined_bounds(
                name,
                &summaries,
                &own_units,
                &positions,
                axis.len(),
                target.as_ref(),
                same_units,
            ) {
                Ok((columns, shape, clashes, gaps)) => {
                    for ((i, other), c) in clashes {
                        let steps = if c.count == 1 {
                            span(c.first, c.last)
                        } else {
                            format!("{} steps ({})", c.count, span(c.first, c.last))
                        };
                        problems.file(
                            &summaries[i].path,
                            format!(
                                "{name} for {steps} differs from {}",
                                summaries[other].path.display()
                            ),
                        );
                    }
                    if !gaps.is_empty() {
                        let steps: Vec<String> =
                            gaps.iter().take(4).map(|&p| show(axis[p])).collect();
                        let listed = if gaps.len() > 3 {
                            format!("{} and {} more", steps[..3].join(", "), gaps.len() - 3)
                        } else {
                            steps.join(", ")
                        };
                        problems.general(format!("no file has {name} for {listed}"));
                    }
                    arrays.push(values_spec(name, a0, &columns, shape));
                }
                Err((i, reason)) => problems.file(&summaries[i].path, reason),
            }
            continue;
        }

        // Metadata every holder must share.
        let is_joined = joined(name);
        let axis_index = a0.dims.iter().position(|d| d == dim);
        let mut attrs = a0.attrs.clone();
        let mut dropped: Vec<String> = Vec::new();
        let mut encoding = a0.encoding.clone();
        let other_dims = |shape: &[u64]| -> Vec<u64> {
            shape
                .iter()
                .enumerate()
                .filter(|(d, _)| Some(*d) != axis_index)
                .map(|(_, s)| *s)
                .collect()
        };
        let mapping = !is_joined && mappings.contains(name.as_str());
        for &i in &hs[1..] {
            let a = &summaries[i].arrays[name];
            let path = &summaries[i].path;
            if mapping {
                // Its value and type mean nothing; every attribute but the
                // descriptive ones defines the grid and must match.
                let keys: std::collections::BTreeSet<&String> =
                    a0.attrs.keys().chain(a.attrs.keys()).collect();
                for key in keys {
                    let (x, y) = (a.attrs.get(key), a0.attrs.get(key));
                    if x == y {
                        continue;
                    }
                    if DESCRIPTIVE_ATTRS.contains(&key.as_str()) {
                        if attrs.remove(key).is_some() {
                            dropped.push(key.clone());
                        }
                        continue;
                    }
                    let shown = |v: Option<&Value>| v.map_or("none".to_string(), Value::to_string);
                    problems.file(
                        path,
                        format!(
                            "{name}: {key} is {}, but {} in {} (a different grid)",
                            shown(x),
                            shown(y),
                            path0.display()
                        ),
                    );
                }
                continue;
            }
            if a.dims != a0.dims {
                problems.file(
                    path,
                    format!(
                        "{name} has dimensions {}, but {} in {}",
                        dims_text(&a.dims),
                        dims_text(&a0.dims),
                        path0.display()
                    ),
                );
                continue;
            }
            if other_dims(&a.shape) != other_dims(&a0.shape) {
                problems.file(
                    path,
                    format!(
                        "{name} has shape {:?}, but {:?} in {}",
                        a.shape,
                        a0.shape,
                        path0.display()
                    ),
                );
            }
            if (a.dtype.kind, a.dtype.size) != (a0.dtype.kind, a0.dtype.size) {
                problems.file(
                    path,
                    format!(
                        "{name} is {}, but {} in {}",
                        a.dtype.zarr_v2(),
                        a0.dtype.zarr_v2(),
                        path0.display()
                    ),
                );
            }
            if a.fill != a0.fill {
                problems.file(
                    path,
                    format!(
                        "{name} has fill value {}, but {} in {}",
                        a.fill,
                        a0.fill,
                        path0.display()
                    ),
                );
            }
            for key in STRICT_ATTRS {
                if a.attrs.get(*key) != a0.attrs.get(*key) {
                    let shown = |v: Option<&Value>| v.map_or("none".to_string(), Value::to_string);
                    problems.file(
                        path,
                        format!(
                            "{name}: {key} is {}, but {} in {}",
                            shown(a.attrs.get(*key)),
                            shown(a0.attrs.get(*key)),
                            path0.display()
                        ),
                    );
                }
            }
            for (key, value) in &a0.attrs {
                if !STRICT_ATTRS.contains(&key.as_str())
                    && a.attrs.get(key) != Some(value)
                    && attrs.remove(key).is_some()
                {
                    dropped.push(key.clone());
                }
            }
            if is_joined && other_dims(&a.chunks) != other_dims(&a0.chunks) {
                problems.file(
                    path,
                    format!(
                        "{name} is stored in chunks of {:?}, but {:?} in {}",
                        a.chunks,
                        a0.chunks,
                        path0.display()
                    ),
                );
            }
            if a.dtype != a0.dtype
                || !matches!((&encoding, &a.encoding), (Some(x), Some(y)) if same_decoding(x, y))
            {
                encoding = None;
            }
            if !is_joined
                && a.shape == a0.shape
                && let (Some(x), Some(y)) = (a.fingerprint, a0.fingerprint)
                && x != y
            {
                problems.file(path, differs(name, name, a, a0, path0));
            }
        }
        if !dropped.is_empty() {
            warnings.push(format!(
                "{name}: dropped attributes that differ between files: {}",
                dropped.join(", ")
            ));
        }
        let mut spec = ArraySpec {
            name: name.clone(),
            dims: a0.dims.clone(),
            shape: a0.shape.clone(),
            chunks: a0.chunks.clone(),
            dtype: a0.dtype.zarr_v2(),
            fill_value: a0.fill.clone(),
            attrs,
            encoding: encoding.as_ref().map(EncodingSpec::from),
            data: DataSpec::File {
                file: h0,
                array: None,
            },
        };
        if let Some(k) = axis_index {
            for &i in hs {
                let a = &summaries[i].arrays[name];
                if a.shape.get(k) != Some(&(positions[i].len() as u64)) {
                    problems.file(
                        &summaries[i].path,
                        format!(
                            "{name} has {} steps along {dim}, but {dim} has {}",
                            a.shape.get(k).copied().unwrap_or(0),
                            positions[i].len()
                        ),
                    );
                }
            }
            // Chunks along the joined axis: the size most files use, so
            // that most chunks pass through unchanged.
            let mut counts: HashMap<u64, usize> = HashMap::new();
            for &i in hs {
                *counts
                    .entry(summaries[i].arrays[name].chunks[k])
                    .or_default() += 1;
            }
            let chunk = counts
                .into_iter()
                .max_by_key(|&(c, n)| (n, c))
                .map_or(1, |(c, _)| c);
            spec.chunks[k] = chunk.max(1);
            spec.shape[k] = axis.len() as u64;
            let mut files = hs.clone();
            files.sort_by_key(|&i| positions[i].first().copied().unwrap_or(0));
            spec.data = DataSpec::Files { files };
        }
        arrays.push(spec);
    }
    problems.check()?;
    if !split.copies.is_empty() {
        for spec in &mut arrays {
            split.rewrite(&spec.name.clone(), &mut spec.attrs);
        }
        for (c, copies) in &split.copies {
            let named: Vec<&str> = copies.iter().map(|(copy, _, _)| copy.as_str()).collect();
            warnings.push(format!(
                "{c} differs between variables, so each has its own: {}",
                some_of(&named.iter().map(|n| n.to_string()).collect::<Vec<_>>())
            ));
        }
    }

    // Global attributes: those all files agree on.
    let mut attrs = first.attrs.clone();
    attrs.retain(|k, v| summaries.iter().all(|s| s.attrs.get(k) == Some(v)));

    let files = summaries
        .iter()
        .zip(&positions)
        .map(|(s, ps)| InputFile {
            path: s.path.clone(),
            size: s.size,
            mtime_ns: s.mtime_ns,
            start: ps.first().copied().unwrap_or(0),
            steps: ps.len() as u64,
        })
        .collect();
    Ok(Aggregate {
        format: FORMAT.to_string(),
        version: VERSION,
        concat_dim: dim.to_string(),
        attrs,
        files,
        arrays,
        warnings,
        computed: None,
    })
}

/// An array of worked-out values: type and attributes from `like`.
fn values_spec(name: &str, like: &ArrayInfo, columns: &[Vec<f64>], shape: Vec<u64>) -> ArraySpec {
    let all: Vec<f64> = columns.iter().flatten().copied().collect();
    let dtype = values_dtype(&all, &like.dtype);
    let mut chunks = shape.clone();
    chunks[0] = shape[0].clamp(1, MAX_AXIS_CHUNK);
    ArraySpec {
        name: name.to_string(),
        dims: like.dims.clone(),
        shape,
        chunks,
        dtype: dtype.zarr_v2(),
        fill_value: like.fill.clone(),
        attrs: like.attrs.clone(),
        encoding: Some(EncodingSpec::from(&Encoding::raw())),
        data: DataSpec::Values {
            columns: columns.iter().map(|c| runs(c)).collect(),
        },
    }
}

/// The joined bounds as columns and their shape, the pairs of files whose
/// copies differ, and the steps no file has bounds for.
type JoinedBounds = (
    Vec<Vec<f64>>,
    Vec<u64>,
    std::collections::BTreeMap<(usize, usize), Clash>,
    Vec<usize>,
);

/// The bounds of the joined coordinate from every file that has them, in
/// the aggregate's units. Copies of the same step must agree.
fn joined_bounds(
    name: &str,
    summaries: &[Summary],
    own_units: &[Option<TimeUnits>],
    positions: &[Vec<u64>],
    steps: usize,
    target: Option<&TimeUnits>,
    same_units: bool,
) -> std::result::Result<JoinedBounds, (usize, String)> {
    let mut columns: Vec<Vec<f64>> = Vec::new();
    let mut owner: Vec<Option<usize>> = vec![None; steps];
    let mut clashes = std::collections::BTreeMap::new();
    for (i, s) in summaries.iter().enumerate() {
        let Some(b) = &s.bounds else { continue };
        if b.name != name {
            return Err((
                i,
                format!("the time bounds are {}, but {name} in other files", b.name),
            ));
        }
        if columns.is_empty() {
            columns = vec![vec![f64::NAN; steps]; b.width];
        } else if columns.len() != b.width {
            return Err((
                i,
                format!(
                    "{name} has {} columns, other files {}",
                    b.width,
                    columns.len()
                ),
            ));
        }
        let convert = |v: f64| -> Option<f64> {
            if same_units {
                return Some(v);
            }
            own_units[i].as_ref()?.convert(v, target?)
        };
        for (row, &p) in positions[i].iter().enumerate() {
            let p = p as usize;
            let mut differs = false;
            for (col, column) in columns.iter_mut().enumerate() {
                let v = convert(b.values[row * b.width + col])
                    .ok_or_else(|| (i, format!("cannot convert {name}")))?;
                match owner[p] {
                    Some(_) if !close(column[p], v) => differs = true,
                    Some(_) => {}
                    None => column[p] = v,
                }
            }
            match owner[p] {
                Some(other) if differs => clash(&mut clashes, (i, other), p as u64),
                Some(_) => {}
                None => owner[p] = Some(i),
            }
        }
    }
    let gaps: Vec<usize> = (0..steps).filter(|&p| owner[p].is_none()).collect();
    let shape = vec![steps as u64, columns.len() as u64];
    Ok((columns, shape, clashes, gaps))
}

impl Aggregate {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("aggregates serialize")
    }

    pub fn from_json(text: &str) -> Result<Self> {
        let agg: Aggregate =
            serde_json::from_str(text).map_err(|e| Error::corrupt(format!("aggregate: {e}")))?;
        if agg.format != FORMAT || agg.version != VERSION {
            return Err(Error::unsupported(format!(
                "aggregate format {:?} version {} (this gateway reads {FORMAT:?} version {VERSION})",
                agg.format, agg.version
            )));
        }
        agg.validate()?;
        Ok(agg)
    }

    /// Write to `path` through a temporary file, so readers never see half
    /// a document.
    pub fn write(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, self.to_json())?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn read(path: &Path) -> Result<Self> {
        Self::from_json(&std::fs::read_to_string(path)?)
    }

    /// Check the references between the parts of a document read from disk.
    fn validate(&self) -> Result<()> {
        let bad = |what: String| Err(Error::corrupt(format!("aggregate: {what}")));
        for spec in &self.arrays {
            if spec.shape.len() != spec.dims.len() || spec.chunks.len() != spec.dims.len() {
                return bad(format!(
                    "{}: dims, shape and chunks differ in length",
                    spec.name
                ));
            }
            if spec.chunks.contains(&0) {
                return bad(format!("{}: zero chunk size", spec.name));
            }
            match &spec.data {
                DataSpec::Values { columns } => {
                    let rows = spec.shape.first().copied().unwrap_or(1);
                    let width = spec.shape.get(1).copied().unwrap_or(1);
                    if spec.shape.len() > 2
                        || columns.len() as u64 != width
                        || columns
                            .iter()
                            .any(|c| c.iter().map(|r| r.2).sum::<u64>() != rows)
                    {
                        return bad(format!("{}: values do not match the shape", spec.name));
                    }
                }
                DataSpec::File { file, .. } if *file >= self.files.len() => {
                    return bad(format!("{}: no input file {file}", spec.name));
                }
                DataSpec::File { .. } | DataSpec::Stored { .. } => {}
                DataSpec::Files { files } => {
                    let Some(axis) = spec.dims.iter().position(|d| *d == self.concat_dim) else {
                        return bad(format!("{}: not along {}", spec.name, self.concat_dim));
                    };
                    let mut end = 0;
                    for &f in files {
                        let Some(input) = self.files.get(f) else {
                            return bad(format!("{}: no input file {f}", spec.name));
                        };
                        if input.start < end || input.start + input.steps > spec.shape[axis] {
                            return bad(format!("{}: input files overlap or overrun", spec.name));
                        }
                        end = input.start + input.steps;
                    }
                }
            }
        }
        Ok(())
    }

    /// The aggregate as a dataset reading the input files on disk, which
    /// must be allowed by `allow` and unchanged since building.
    pub fn open(&self, allow: Allow) -> Result<Dataset> {
        self.dataset(Arc::new(FileInputs {
            files: self.files.clone(),
            allow,
        }))
    }

    /// Whether some arrays are in a data file next to the document.
    pub fn has_stored(&self) -> bool {
        self.arrays
            .iter()
            .any(|a| matches!(a.data, DataSpec::Stored { .. }))
    }

    /// As [`Aggregate::open`], with stored arrays read from `data`.
    pub fn open_stored(&self, allow: Allow, data: &Path) -> Result<Dataset> {
        let file = std::fs::File::open(data)
            .map_err(|e| Error::corrupt(format!("{}: {e}", data.display())))?;
        let inputs = Arc::new(FileInputs {
            files: self.files.clone(),
            allow,
        });
        self.dataset_with(inputs, Some(Arc::new(file)))
    }

    /// The aggregate as a dataset reading its inputs from `inputs`.
    pub fn dataset(&self, inputs: Arc<dyn Inputs>) -> Result<Dataset> {
        self.dataset_with(inputs, None)
    }

    fn dataset_with(
        &self,
        inputs: Arc<dyn Inputs>,
        data: Option<Arc<std::fs::File>>,
    ) -> Result<Dataset> {
        let format = if self.computed.is_some() {
            "computed"
        } else {
            "aggregate"
        };
        let mut dataset = Dataset {
            format: format.to_string(),
            attrs: self.attrs.clone(),
            warnings: self.warnings.clone(),
            ..Default::default()
        };
        for spec in &self.arrays {
            let dtype = parse_dtype(&spec.dtype)
                .map_err(|e| Error::corrupt(format!("aggregate: {}: {e}", spec.name)))?;
            let fill_value = parse_fill(Some(&spec.fill_value), &dtype);
            let encoding = spec.encoding.as_ref().map(Encoding::from);
            let source: Arc<dyn ArraySource> = match &spec.data {
                DataSpec::Values { columns } => {
                    let columns: Vec<Vec<f64>> = columns.iter().map(|c| expand(c)).collect();
                    let rows = spec.shape.first().copied().unwrap_or(1) as usize;
                    let values: Vec<f64> = (0..rows)
                        .flat_map(|r| columns.iter().map(move |c| c[r]))
                        .collect();
                    Arc::new(ValuesSource {
                        raw: from_f64s(&values, &dtype),
                        row_bytes: columns.len() * dtype.size,
                        rows_per_chunk: spec.chunks.first().copied().unwrap_or(1) as usize,
                        label: format!("worked out while joining {} files", self.files.len()),
                    })
                }
                DataSpec::File { file, array } => Arc::new(FileArraySource {
                    inputs: inputs.clone(),
                    file: *file,
                    name: array.clone().unwrap_or_else(|| spec.name.clone()),
                    dtype,
                    encoding,
                    label: format!("as in {}", self.files[*file].path.display()),
                }),
                DataSpec::Files { files } => {
                    let axis = spec
                        .dims
                        .iter()
                        .position(|d| *d == self.concat_dim)
                        .unwrap_or(0);
                    let mut parts: Vec<Part> = files
                        .iter()
                        .map(|&f| Part {
                            file: f,
                            start: self.files[f].start,
                            steps: self.files[f].steps,
                        })
                        .collect();
                    parts.sort_by_key(|p| p.start);
                    Arc::new(JoinedSource {
                        inputs: inputs.clone(),
                        name: spec.name.clone(),
                        axis,
                        shape: spec.shape.clone(),
                        chunks: spec.chunks.clone(),
                        dtype,
                        fill: fill_value
                            .to_raw(&dtype)
                            .unwrap_or_else(|| vec![0; dtype.size]),
                        encoding,
                        label: format!(
                            "joined from {} files along {}",
                            parts.len(),
                            self.concat_dim
                        ),
                        parts,
                    })
                }
                DataSpec::Stored { offset } => {
                    let file = data.clone().ok_or_else(|| {
                        Error::corrupt(format!("{}: stored, but there is no data file", spec.name))
                    })?;
                    let chunk_bytes = spec.chunks.iter().product::<u64>() * dtype.size as u64;
                    Arc::new(StoredSource {
                        file,
                        offset: *offset,
                        chunk_bytes,
                        grid: spec
                            .shape
                            .iter()
                            .zip(&spec.chunks)
                            .map(|(s, c)| s.div_ceil(*c))
                            .collect(),
                    })
                }
            };
            dataset.arrays.insert(
                spec.name.clone(),
                Array {
                    name: spec.name.clone(),
                    dims: spec.dims.clone(),
                    shape: spec.shape.clone(),
                    chunks: spec.chunks.clone(),
                    dtype,
                    fill_value,
                    attrs: spec.attrs.clone(),
                    source,
                },
            );
        }
        Ok(dataset)
    }
}

#[cfg(test)]
mod tests;
