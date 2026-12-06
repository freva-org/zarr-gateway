//! Format adapters: each turns a file into a [`Dataset`] whose arrays read
//! their chunks straight from the original file.

pub mod aggregate;
pub mod compute;
pub mod contiguous;
pub mod file;
pub mod grib2;
pub mod hdf5_nc4;
pub mod inline;
pub mod kerchunk;
pub mod netcdf3;

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use zarr_gateway_core::{Dataset, Error, Result};

/// File formats the gateway recognises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    NetCdf3,
    Hdf5,
    Grib,
    /// kerchunk references in one JSON file.
    KerchunkJson,
    /// kerchunk references as a directory of Parquet files.
    KerchunkParquet,
}

impl Format {
    pub fn as_str(&self) -> &'static str {
        match self {
            Format::NetCdf3 => "netcdf3",
            Format::Hdf5 => "netcdf4/hdf5",
            Format::Grib => "grib",
            Format::KerchunkJson => "kerchunk json",
            Format::KerchunkParquet => "kerchunk parquet",
        }
    }
}

const HDF5_MAGIC: &[u8; 8] = b"\x89HDF\r\n\x1a\n";

/// Identify a file by its magic bytes, or a directory as Parquet references.
pub fn sniff(path: &Path) -> Result<Option<Format>> {
    if path.is_dir() {
        return Ok(kerchunk::is_parquet_store(path).then_some(Format::KerchunkParquet));
    }
    let mut head = [0u8; 64];
    let mut f = File::open(path)?;
    let n = f.read(&mut head)?;
    let head = &head[..n];
    Ok(
        if head.len() >= 4 && &head[..3] == b"CDF" && matches!(head[3], 1 | 2 | 5) {
            Some(Format::NetCdf3)
        } else if head.starts_with(HDF5_MAGIC) {
            Some(Format::Hdf5)
        } else if head.starts_with(b"GRIB") {
            Some(Format::Grib)
        } else if head.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') {
            Some(Format::KerchunkJson)
        } else {
            None
        },
    )
}

/// Which files a reference store may read, and the path to open for each.
/// The server allows only files under its directories; local tools such as
/// `inspect` allow everything.
#[derive(Clone)]
pub struct Allow(Arc<AllowFn>);

type AllowFn = dyn Fn(&Path) -> Result<PathBuf> + Send + Sync;

impl Allow {
    /// Any file, as given.
    pub fn all() -> Self {
        Allow(Arc::new(|path| Ok(path.to_path_buf())))
    }

    /// `check` returns the path to open, or an error (usually
    /// [`Error::Forbidden`]).
    pub fn new(check: impl Fn(&Path) -> Result<PathBuf> + Send + Sync + 'static) -> Self {
        Allow(Arc::new(check))
    }

    pub fn resolve(&self, path: &Path) -> Result<PathBuf> {
        (self.0)(path)
    }
}

impl Default for Allow {
    fn default() -> Self {
        Allow::all()
    }
}

/// Describe `path` as a virtual dataset; references may point anywhere.
pub fn open(path: &Path) -> Result<Dataset> {
    open_with(path, &Allow::all())
}

/// Describe `path` as a virtual dataset; references may only point where
/// `allow` says.
pub fn open_with(path: &Path, allow: &Allow) -> Result<Dataset> {
    match sniff(path)? {
        Some(Format::NetCdf3) => netcdf3::open(path),
        Some(Format::Hdf5) => hdf5_nc4::open(path),
        Some(Format::Grib) => grib2::open(path),
        Some(Format::KerchunkJson) => kerchunk::open_json(path, allow),
        Some(Format::KerchunkParquet) => kerchunk::open_parquet(path, allow),
        None => Err(Error::unsupported(format!(
            "{}: not a netCDF, HDF5 or GRIB file, nor kerchunk references",
            path.display()
        ))),
    }
}

/// Whether `path` is something [`open`] may describe: a file, or a directory
/// of Parquet references.
pub fn is_store_path(path: &Path) -> bool {
    path.is_file() || (path.is_dir() && kerchunk::is_parquet_store(path))
}

/// The file whose identity (inode, size, mtime) stands for `path` in caches.
/// For Parquet references, a directory, that is its `.zmetadata`.
pub fn identity_path(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.join(".zmetadata")
    } else {
        path.to_path_buf()
    }
}
