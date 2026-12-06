//! Chunk sources of an aggregate: arrays joined from many files, and
//! arrays taken from one of them. Input files are opened when one of their
//! chunks is first needed.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use moka::sync::Cache;
use parking_lot::Mutex;
use zarr_gateway_core::{
    Array, ArraySource, Chunk, DType, Dataset, Encoding, Error, Filter, Result,
};

use super::InputFile;
use super::data::decoded_chunk;
use crate::Allow;
use crate::file::FileIdentity;

/// The datasets of an aggregate's input files.
pub trait Inputs: Send + Sync {
    fn dataset(&self, file: usize) -> Result<Arc<Dataset>>;
}

/// How long an opened input is trusted before it is `stat`ed again.
const REVALIDATE_AFTER: Duration = Duration::from_secs(5);

struct Opened {
    identity: FileIdentity,
    dataset: Arc<Dataset>,
    checked: Mutex<Instant>,
}

/// Opened input files, shared by all aggregates. Each keeps a file open,
/// so there are never more than the process may have open.
fn opened() -> &'static Cache<PathBuf, Arc<Opened>> {
    static CACHE: OnceLock<Cache<PathBuf, Arc<Opened>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Cache::builder()
            .max_capacity(crate::file::open_file_budget(1024))
            .time_to_idle(Duration::from_secs(600))
            .build()
    })
}

/// Forget every opened input (tests that change files on disk).
#[cfg(test)]
pub(super) fn forget_opened() {
    opened().invalidate_all();
}

/// Open `path`; if the process has no file handles left, let go of every
/// opened input not in use right now and try once more.
pub(super) fn open_input_retrying(path: &std::path::Path) -> Result<Dataset> {
    match super::open_input(path) {
        Err(e) if e.is_out_of_files() => {
            tracing::warn!(
                "out of file handles opening {}; closing cached inputs",
                path.display()
            );
            let cache = opened();
            cache.invalidate_all();
            cache.run_pending_tasks();
            super::open_input(path)
        }
        other => other,
    }
}

/// Input files on disk, checked against the size and mtime recorded when
/// the aggregate was built.
pub struct FileInputs {
    pub files: Vec<InputFile>,
    pub allow: Allow,
}

impl Inputs for FileInputs {
    fn dataset(&self, file: usize) -> Result<Arc<Dataset>> {
        let input = self
            .files
            .get(file)
            .ok_or_else(|| Error::corrupt(format!("aggregate has no input file {file}")))?;
        let path = self.allow.resolve(&input.path)?;
        let cache = opened();
        if let Some(entry) = cache.get(&path) {
            let mut checked = entry.checked.lock();
            if checked.elapsed() < REVALIDATE_AFTER && input.matches(&entry.identity) {
                return Ok(entry.dataset.clone());
            }
            let identity = FileIdentity::of(&path)?;
            if identity == entry.identity && input.matches(&identity) {
                *checked = Instant::now();
                return Ok(entry.dataset.clone());
            }
        }
        let identity = FileIdentity::of(&path)?;
        if !input.matches(&identity) {
            return Err(Error::Changed(format!(
                "{}: changed since the aggregate was built",
                input.path.display()
            )));
        }
        let dataset = Arc::new(open_input_retrying(&path)?);
        cache.insert(
            path,
            Arc::new(Opened {
                identity,
                dataset: dataset.clone(),
                checked: Mutex::new(Instant::now()),
            }),
        );
        // Evict now rather than in moka's next batch: a burst of requests
        // for new files would otherwise keep far more open than allowed.
        // Only after opening a file, which costs far more.
        cache.run_pending_tasks();
        Ok(dataset)
    }
}

/// Whether chunks in `a` decode like chunks in `b`: compression levels do
/// not matter for decoding.
pub fn same_decoding(a: &Encoding, b: &Encoding) -> bool {
    let norm = |f: &Filter| match f {
        Filter::Deflate { .. } => Filter::Deflate { level: 0 },
        Filter::Zstd { .. } => Filter::Zstd { level: 0 },
        other => other.clone(),
    };
    a.filters.len() == b.filters.len()
        && a.filters
            .iter()
            .zip(&b.filters)
            .all(|(x, y)| norm(x) == norm(y))
        && a.compressor.as_ref().map(norm) == b.compressor.as_ref().map(norm)
}

fn input_array<'a>(
    dataset: &'a Dataset,
    name: &str,
    file: &dyn Fn() -> String,
) -> Result<&'a Array> {
    dataset
        .arrays
        .get(name)
        .ok_or_else(|| Error::Changed(format!("{}: has no array {name} any more", file())))
}

/// Whether `array` can hand its chunks out as the aggregate's: same type
/// and an encoding that decodes the same.
fn can_delegate(array: &Array, dtype: &DType, encoding: &Option<Encoding>) -> bool {
    array.dtype == *dtype
        && match (encoding, array.source.native_encoding()) {
            (Some(ours), Some(theirs)) => same_decoding(ours, &theirs),
            _ => false,
        }
}

/// One file's part of a joined array: steps `start..start + steps`.
#[derive(Clone, Copy, Debug)]
pub struct Part {
    pub file: usize,
    pub start: u64,
    pub steps: u64,
}

/// An array joined along `axis` from several files.
pub struct JoinedSource {
    pub inputs: Arc<dyn Inputs>,
    pub name: String,
    pub axis: usize,
    pub shape: Vec<u64>,
    pub chunks: Vec<u64>,
    pub dtype: DType,
    /// One element of the fill value in `dtype`, for steps without data.
    pub fill: Vec<u8>,
    /// What chunks are advertised in; `None`: always decoded.
    pub encoding: Option<Encoding>,
    /// Sorted by `start`, without gaps or overlaps.
    pub parts: Vec<Part>,
    pub label: String,
}

impl JoinedSource {
    fn path(&self, file: usize) -> String {
        format!("input file {file} of {}", self.name)
    }

    /// Build the chunk from the pieces of the input chunks it overlaps.
    fn assemble(&self, idx: &[u64], lo: u64, hi: u64, parts: &[Part]) -> Result<Chunk> {
        let size = self.dtype.size;
        let c = self.chunks[self.axis];
        let outer: u64 = self.chunks[..self.axis].iter().product();
        let inner = self.chunks[self.axis + 1..].iter().product::<u64>() as usize * size;
        let len: u64 = self.chunks.iter().product();
        let mut out = self.fill.repeat(len as usize);
        for part in parts {
            let dataset = self.inputs.dataset(part.file)?;
            let array = input_array(&dataset, &self.name, &|| self.path(part.file))?;
            let same_rest = array
                .chunks
                .iter()
                .zip(&self.chunks)
                .enumerate()
                .all(|(d, (a, b))| d == self.axis || a == b);
            if !same_rest || array.chunks.len() != self.chunks.len() {
                return Err(Error::Changed(format!(
                    "{}: its chunks changed since the aggregate was built",
                    self.path(part.file)
                )));
            }
            let cf = array.chunks[self.axis];
            // Rows of this file inside the output chunk, in file coordinates.
            let a = lo.max(part.start) - part.start;
            let b = hi.min(part.start + part.steps) - part.start;
            for q in a / cf..b.div_ceil(cf) {
                let (s0, s1) = (a.max(q * cf), b.min(q * cf + cf));
                let mut sub = idx.to_vec();
                sub[self.axis] = q;
                let Some(raw) = decoded_chunk(array, &sub, self.dtype.order)? else {
                    continue; // missing: keep the fill value
                };
                let rows = (s1 - s0) as usize * inner;
                for o in 0..outer {
                    let src = ((o * cf + s0 - q * cf) as usize) * inner;
                    let dst = ((o * c + part.start + s0 - lo) as usize) * inner;
                    out[dst..dst + rows].copy_from_slice(&raw[src..src + rows]);
                }
            }
        }
        Ok(Chunk::Raw(out))
    }
}

impl ArraySource for JoinedSource {
    fn native_encoding(&self) -> Option<Encoding> {
        self.encoding.clone()
    }

    fn fetch(&self, idx: &[u64], prefer_native: bool) -> Result<Chunk> {
        let c = self.chunks[self.axis];
        let lo = idx[self.axis] * c;
        let hi = (lo + c).min(self.shape[self.axis]);
        let first = self.parts.partition_point(|p| p.start + p.steps <= lo);
        let end = self.parts.partition_point(|p| p.start < hi);
        let parts = &self.parts[first..end.max(first)];
        if let [part] = parts
            && lo >= part.start
        {
            // The output chunk may be one of the file's chunks as it is.
            let dataset = self.inputs.dataset(part.file)?;
            let array = input_array(&dataset, &self.name, &|| self.path(part.file))?;
            let local = lo - part.start;
            if array.chunks.get(self.axis) == Some(&c)
                && local.is_multiple_of(c)
                && hi - lo == c.min(part.steps - local)
                && can_delegate(array, &self.dtype, &self.encoding)
            {
                let mut sub = idx.to_vec();
                sub[self.axis] = local / c;
                return array.source.fetch(&sub, prefer_native);
            }
        }
        self.assemble(idx, lo, hi, parts)
    }

    fn describe(&self) -> String {
        self.label.clone()
    }
}

/// An array taken as it is from one input file.
pub struct FileArraySource {
    pub inputs: Arc<dyn Inputs>,
    pub file: usize,
    pub name: String,
    pub dtype: DType,
    pub encoding: Option<Encoding>,
    pub label: String,
}

impl ArraySource for FileArraySource {
    fn native_encoding(&self) -> Option<Encoding> {
        self.encoding.clone()
    }

    fn fetch(&self, idx: &[u64], prefer_native: bool) -> Result<Chunk> {
        let dataset = self.inputs.dataset(self.file)?;
        let array = input_array(&dataset, &self.name, &|| {
            format!("input file {}", self.file)
        })?;
        if can_delegate(array, &self.dtype, &self.encoding) {
            return array.source.fetch(idx, prefer_native);
        }
        Ok(match decoded_chunk(array, idx, self.dtype.order)? {
            Some(raw) => Chunk::Raw(raw),
            None => Chunk::Missing,
        })
    }

    fn describe(&self) -> String {
        self.label.clone()
    }
}

/// Computed values in a data file: every chunk in full, C order, from
/// `offset` on.
pub struct StoredSource {
    pub file: Arc<std::fs::File>,
    pub offset: u64,
    pub chunk_bytes: u64,
    /// Chunks per dimension.
    pub grid: Vec<u64>,
}

impl ArraySource for StoredSource {
    fn native_encoding(&self) -> Option<Encoding> {
        Some(Encoding::raw())
    }

    fn fetch(&self, idx: &[u64], _prefer_native: bool) -> Result<Chunk> {
        use std::os::unix::fs::FileExt;
        let mut n = 0u64;
        for (i, g) in idx.iter().zip(&self.grid) {
            n = n * g + i;
        }
        let mut out = vec![0u8; self.chunk_bytes as usize];
        self.file
            .read_exact_at(&mut out, self.offset + n * self.chunk_bytes)
            .map_err(|e| Error::corrupt(format!("computed data: {e}")))?;
        Ok(Chunk::Native(out))
    }

    fn describe(&self) -> String {
        "computed, in the data file next to the document".to_string()
    }
}

/// Values worked out while building, held in memory. Chunks split the
/// first dimension.
pub struct ValuesSource {
    /// C order, little-endian.
    pub raw: Vec<u8>,
    pub row_bytes: usize,
    pub rows_per_chunk: usize,
    pub label: String,
}

impl ArraySource for ValuesSource {
    fn native_encoding(&self) -> Option<Encoding> {
        Some(Encoding::raw())
    }

    fn fetch(&self, idx: &[u64], _prefer_native: bool) -> Result<Chunk> {
        let chunk_bytes = self.rows_per_chunk * self.row_bytes;
        let start = (idx.first().copied().unwrap_or(0) as usize * chunk_bytes).min(self.raw.len());
        let end = (start + chunk_bytes).min(self.raw.len());
        let mut out = self.raw[start..end].to_vec();
        out.resize(chunk_bytes, 0);
        Ok(Chunk::Native(out))
    }

    fn describe(&self) -> String {
        self.label.clone()
    }
}
