//! Aggregates and computed datasets over HTTP.
//!
//! A request names files and patterns; the server expands and checks them,
//! answers right away and builds in the background, at most `builds` at
//! once. Built aggregates are stored as `{dir}/{id}.json`, where the id is a
//! hash of the options and the sorted files, so the same request always
//! leads to the same store. Serving an aggregate refreshes its mtime at most
//! once a day; those unused for `keep_unused` days are deleted.
//!
//! Computed datasets (means over time and area of an aggregate or a file)
//! are jobs of the same kind, in the same slots, stored the same way, with
//! their values in a data file next to the document: `{id}.{n}.data`, a new
//! name for every computation, so a document never meets another's data.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use zarr_gateway_core::{EncodingOptions, Result};
use zarr_gateway_formats::Allow;
use zarr_gateway_formats::aggregate::{Aggregate, Options, Problems, build};
use zarr_gateway_formats::compute;
use zarr_gateway_formats::file::FileIdentity;

use crate::access::Identity;
use crate::cache::Loaded;

/// Settings for aggregates.
#[derive(Clone, Debug)]
pub struct AggregateSettings {
    /// Where stored aggregates live; `None` turns aggregates off.
    pub dir: Option<PathBuf>,
    /// Days an aggregate may go unused before it is deleted; 0 keeps them.
    pub keep_unused: f64,
    /// Most files per request, after expanding patterns.
    pub max_files: usize,
    /// Aggregates built at the same time; more wait in line.
    pub builds: usize,
    /// Files one build reads at the same time; time chunks one
    /// computation reads at the same time.
    pub reads: usize,
    /// Most data one computation may read, in GB uncompressed; 0: no limit.
    pub compute_max_gb: f64,
}

impl Default for AggregateSettings {
    fn default() -> Self {
        Self {
            dir: None,
            keep_unused: 30.0,
            max_files: 10_000,
            builds: 2,
            reads: 8,
            compute_max_gb: 500.0,
        }
    }
}

impl AggregateSettings {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.keep_unused.is_finite() && self.keep_unused >= 0.0,
            "aggregates.keep_unused must be 0 (keep) or a number of days"
        );
        anyhow::ensure!(
            self.max_files >= 1,
            "aggregates.max_files must be at least 1"
        );
        anyhow::ensure!(self.builds >= 1, "aggregates.builds must be at least 1");
        anyhow::ensure!(
            (1..=64).contains(&self.reads),
            "aggregates.reads must be between 1 and 64"
        );
        anyhow::ensure!(
            self.compute_max_gb.is_finite() && self.compute_max_gb >= 0.0,
            "aggregates.compute_max_gb must be 0 (no limit) or a number of GB"
        );
        Ok(())
    }
}

/// A build logs its progress every this many files.
const PROGRESS_EVERY: usize = 100;

/// How long an opened aggregate is trusted before its document is
/// `stat`ed again.
const REVALIDATE_AFTER: Duration = Duration::from_secs(5);
/// Serving refreshes an aggregate's mtime when it is older than this.
const TOUCH_AFTER: Duration = Duration::from_secs(86_400);
/// Failed builds are remembered this long, for status requests.
const KEEP_FAILED: Duration = Duration::from_secs(3_600);
/// Temporary files of builds that died are deleted after this long, and so
/// are data files no document refers to.
const STALE_TMP: Duration = Duration::from_secs(86_400);
/// How often a served computed dataset checks that its inputs are unchanged.
const INPUTS_EVERY: Duration = Duration::from_secs(60);
/// The prefix of a signed link's path claim that names an aggregate.
pub const LINK_CLAIM: &str = "aggregate:";

/// The id of the aggregate of `files` (sorted, canonical) joined along
/// `concat_dim`: 32 hex digits.
pub fn aggregate_id(files: &[PathBuf], concat_dim: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"zarr-gateway aggregate 1\0");
    hash.update(concat_dim.as_bytes());
    hash.update([0]);
    for file in files {
        hash.update(file.as_os_str().as_encoded_bytes());
        hash.update([0]);
    }
    hash.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn is_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The id of a computed dataset: of its source (an aggregate id or a file)
/// and the request, 32 hex digits.
pub fn computed_id(source: &str, request: &compute::Request) -> String {
    let mut hash = Sha256::new();
    hash.update(b"zarr-gateway computed 1\0");
    hash.update(source.as_bytes());
    hash.update([0]);
    hash.update(serde_json::to_vec(request).unwrap_or_default());
    hash.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

enum Job {
    Building {
        /// Files read (aggregates) or time steps (computed datasets).
        read: Arc<AtomicUsize>,
        total: usize,
        /// For a computed dataset: what it computes.
        what: Option<String>,
    },
    Failed {
        problems: Problems,
        total: usize,
        what: Option<String>,
        at: Instant,
    },
}

/// Where an aggregate or computed dataset stands.
pub enum Status {
    Building {
        read: usize,
        total: usize,
        what: Option<String>,
    },
    Failed {
        problems: Problems,
        total: usize,
        what: Option<String>,
    },
    Ready(Arc<Opened>),
    Unknown,
}

/// A stored aggregate or computed dataset, opened for serving.
pub struct Opened {
    pub aggregate: Aggregate,
    pub loaded: Arc<Loaded>,
    /// Whether every input lies under a public prefix.
    pub public: bool,
    checked: Mutex<Instant>,
    /// When the inputs of a computed dataset were last found unchanged.
    inputs_checked: Mutex<Instant>,
}

impl Opened {
    /// Sizes of the dimensions and the names of the arrays that are not
    /// coordinates, for status answers.
    pub fn summary(&self) -> (std::collections::BTreeMap<String, u64>, Vec<String>) {
        let dataset = &self.loaded.dataset;
        let mut dims = std::collections::BTreeMap::new();
        for array in dataset.arrays.values() {
            for (d, s) in array.dims.iter().zip(&array.shape) {
                dims.entry(d.clone()).or_insert(*s);
            }
        }
        let variables = dataset
            .arrays
            .keys()
            .filter(|name| !dims.contains_key(*name))
            .cloned()
            .collect();
        (dims, variables)
    }
}

/// Whether a path lies under a public prefix.
pub type IsPublic = dyn Fn(&Path) -> bool + Send + Sync;

pub struct Aggregates {
    pub settings: AggregateSettings,
    dir: PathBuf,
    jobs: Mutex<HashMap<String, Job>>,
    permits: Arc<tokio::sync::Semaphore>,
    opened: moka::sync::Cache<String, Arc<Opened>>,
    /// Which input files builds and served aggregates may read.
    allow: Allow,
    is_public: Box<IsPublic>,
    encoding: EncodingOptions,
}

impl Aggregates {
    pub fn new(
        settings: AggregateSettings,
        allow: Allow,
        is_public: Box<IsPublic>,
        encoding: EncodingOptions,
    ) -> anyhow::Result<Self> {
        settings.validate()?;
        let dir = settings
            .dir
            .clone()
            .ok_or_else(|| anyhow::anyhow!("aggregates need a directory"))?;
        if !dir.exists() {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .map_err(|e| anyhow::anyhow!("cannot create {}: {e}", dir.display()))?;
        }
        anyhow::ensure!(dir.is_dir(), "{} is not a directory", dir.display());
        Ok(Self {
            permits: Arc::new(tokio::sync::Semaphore::new(settings.builds)),
            settings,
            dir,
            jobs: Mutex::new(HashMap::new()),
            opened: moka::sync::Cache::builder()
                .max_capacity(256)
                .time_to_idle(Duration::from_secs(600))
                .build(),
            allow,
            is_public,
            encoding,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// The most a computation may read, in bytes; `None`: no limit.
    pub fn compute_limit(&self) -> Option<u64> {
        (self.settings.compute_max_gb > 0.0).then_some((self.settings.compute_max_gb * 1e9) as u64)
    }

    /// Where the aggregate or computed dataset `id` stands. Blocking: may
    /// read its document.
    pub fn status(&self, id: &str) -> Result<Status> {
        match self.jobs.lock().get(id) {
            Some(Job::Building { read, total, what }) => {
                return Ok(Status::Building {
                    read: read.load(Ordering::Relaxed),
                    total: *total,
                    what: what.clone(),
                });
            }
            Some(Job::Failed {
                problems,
                total,
                what,
                ..
            }) => {
                return Ok(Status::Failed {
                    problems: problems.clone(),
                    total: *total,
                    what: what.clone(),
                });
            }
            None => {}
        }
        Ok(match self.open(id)? {
            Some(opened) => Status::Ready(opened),
            None => Status::Unknown,
        })
    }

    /// The stored aggregate `id`, if there is one. Blocking.
    fn open(&self, id: &str) -> Result<Option<Arc<Opened>>> {
        let path = self.path(id);
        if let Some(opened) = self.opened.get(id) {
            let fresh = {
                let mut checked = opened.checked.lock();
                if checked.elapsed() < REVALIDATE_AFTER {
                    true
                } else {
                    match FileIdentity::of(&path) {
                        Ok(now) if same_document(&now, &opened.loaded.identity) => {
                            touch(&path, &now);
                            *checked = Instant::now();
                            true
                        }
                        _ => false,
                    }
                }
            };
            if fresh {
                check_inputs(&opened)?;
                return Ok(Some(opened));
            }
            self.opened.invalidate(id);
        }
        let identity = match FileIdentity::of(&path) {
            Ok(identity) => identity,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let aggregate = Aggregate::read(&path)?;
        let dataset = match &aggregate.computed {
            Some(computed) => {
                if computed.data.is_empty() || computed.data.contains('/') {
                    return Err(zarr_gateway_core::Error::corrupt(format!(
                        "{id}: bad data file name {:?}",
                        computed.data
                    )));
                }
                aggregate.open_stored(self.allow.clone(), &self.dir.join(&computed.data))?
            }
            None => aggregate.open(self.allow.clone())?,
        };
        let public = aggregate.files.iter().all(|f| (self.is_public)(&f.path));
        touch(&path, &identity);
        let long_ago = Instant::now()
            .checked_sub(INPUTS_EVERY * 2)
            .unwrap_or_else(Instant::now);
        let opened = Arc::new(Opened {
            loaded: Arc::new(Loaded::new(identity, dataset, &self.encoding)),
            aggregate,
            public,
            checked: Mutex::new(Instant::now()),
            inputs_checked: Mutex::new(long_ago),
        });
        check_inputs(&opened)?;
        self.opened.insert(id.to_string(), opened.clone());
        Ok(Some(opened))
    }

    /// Ask for the aggregate of `files` (sorted, canonical, checked): the
    /// stored one if its inputs are unchanged, the one being built, or a
    /// new build. Returns its id and whether a build was started.
    /// Blocking; builds are spawned on `runtime`. As root, a build reads
    /// the files as `reader` and stores the result as the gateway.
    pub fn request(
        self: &Arc<Self>,
        files: Vec<PathBuf>,
        concat_dim: String,
        runtime: &tokio::runtime::Handle,
        reader: Option<Arc<Identity>>,
    ) -> Result<(String, bool)> {
        let id = aggregate_id(&files, &concat_dim);
        if let Ok(Some(opened)) = self.open(&id)
            && !self.jobs.lock().contains_key(&id)
            && inputs_unchanged(&opened.aggregate)
        {
            return Ok((id, false));
        }
        let read = Arc::new(AtomicUsize::new(0));
        let total = files.len();
        {
            let mut jobs = self.jobs.lock();
            jobs.retain(
                |_, job| !matches!(job, Job::Failed { at, .. } if at.elapsed() > KEEP_FAILED),
            );
            if matches!(jobs.get(&id), Some(Job::Building { .. })) {
                return Ok((id, false));
            }
            jobs.insert(
                id.clone(),
                Job::Building {
                    read: read.clone(),
                    total,
                    what: None,
                },
            );
        }
        let this = self.clone();
        let job_id = id.clone();
        runtime.spawn(async move {
            if this.permits.available_permits() == 0 {
                tracing::info!(
                    "aggregate {job_id}: waiting for one of {} builds to finish",
                    this.settings.builds
                );
            }
            let permit = this.permits.clone().acquire_owned().await;
            let worker = this.clone();
            let build_id = job_id.clone();
            let reads = worker.settings.reads;
            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let options = Options { concat_dim };
                let started = Instant::now();
                tracing::info!(
                    "aggregate {build_id}: reading {total} files along {}, {reads} at a time",
                    options.concat_dim
                );
                let progress = |n: usize| {
                    read.store(n, Ordering::Relaxed);
                    if n.is_multiple_of(PROGRESS_EVERY) && n < total {
                        let rate = n as f64 / started.elapsed().as_secs_f64();
                        tracing::info!(
                            "aggregate {build_id}: read {n} of {total} files ({rate:.1} files/s, about {:.0} s left)",
                            (total - n) as f64 / rate
                        );
                    }
                };
                let built = || build(&files, &options, &worker.allow, reads, &progress);
                let built = match &reader {
                    None => built(),
                    Some(id) => crate::fsid::as_user(id, built).unwrap_or_else(|e| {
                        Err(Problems::one(format!("cannot read as {}: {e}", id.name)))
                    }),
                };
                let result = match built {
                    Ok(aggregate) => aggregate
                        .write(&worker.path(&build_id))
                        .map_err(|e| Problems::one(format!("cannot store the aggregate: {e}"))),
                    Err(problems) => Err(problems),
                };
                let secs = started.elapsed().as_secs_f64();
                match &result {
                    Ok(()) => tracing::info!(
                        "aggregate {build_id}: ready after {secs:.1} s ({:.1} files/s)",
                        total as f64 / secs
                    ),
                    Err(problems) => tracing::info!(
                        "aggregate {build_id}: failed after {secs:.1} s with {} problems, the first: {}",
                        problems.len(),
                        problems.list.first().map_or(String::new(), |p| match &p.file {
                            Some(f) => format!("{}: {}", f.display(), p.reason),
                            None => p.reason.clone(),
                        })
                    ),
                }
                result
            })
            .await;
            this.opened.invalidate(&job_id);
            let mut jobs = this.jobs.lock();
            let failed = |problems| Job::Failed {
                problems,
                total,
                what: None,
                at: Instant::now(),
            };
            match result {
                Ok(Ok(())) => {
                    jobs.remove(&job_id);
                }
                Ok(Err(problems)) => {
                    jobs.insert(job_id, failed(problems));
                }
                Err(e) => {
                    let reason = format!("building failed: {e}");
                    jobs.insert(job_id, failed(Problems::one(reason)));
                }
            }
        });
        Ok((id, true))
    }

    /// Ask for a computed dataset `id`: the stored one if its inputs are
    /// unchanged, the one being computed, or a new computation of `request`
    /// on `loaded`, reading `steps` time steps in all. `files` are the
    /// input files to record, `source` names the aggregate or file, `what`
    /// says what is computed. Returns whether a computation started.
    /// Blocking; computations are spawned on `runtime`. As root, the
    /// inputs are read as `reader` and the result is written as the
    /// gateway.
    #[allow(clippy::too_many_arguments)]
    pub fn compute(
        self: &Arc<Self>,
        id: &str,
        loaded: Arc<Loaded>,
        request: compute::Request,
        files: Vec<zarr_gateway_formats::aggregate::InputFile>,
        source: String,
        steps: usize,
        what: String,
        runtime: &tokio::runtime::Handle,
        reader: Option<Arc<Identity>>,
    ) -> bool {
        if let Ok(Some(opened)) = self.open(id)
            && !self.jobs.lock().contains_key(id)
            && inputs_unchanged(&opened.aggregate)
        {
            return false;
        }
        let read = Arc::new(AtomicUsize::new(0));
        {
            let mut jobs = self.jobs.lock();
            jobs.retain(
                |_, job| !matches!(job, Job::Failed { at, .. } if at.elapsed() > KEEP_FAILED),
            );
            if matches!(jobs.get(id), Some(Job::Building { .. })) {
                return false;
            }
            jobs.insert(
                id.to_string(),
                Job::Building {
                    read: read.clone(),
                    total: steps,
                    what: Some(what.clone()),
                },
            );
        }
        let this = self.clone();
        let job_id = id.to_string();
        let what2 = what.clone();
        runtime.spawn(async move {
            if this.permits.available_permits() == 0 {
                tracing::info!(
                    "computed {job_id}: waiting for one of {} builds to finish",
                    this.settings.builds
                );
            }
            let permit = this.permits.clone().acquire_owned().await;
            let worker = this.clone();
            let run_id = job_id.clone();
            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let started = Instant::now();
                tracing::info!("computed {run_id}: {what} of {source}, {steps} steps");
                let plan = compute::plan(&loaded.dataset, &request).map_err(|problems| {
                    let mut p = Problems::default();
                    for reason in problems {
                        p.list
                            .push(zarr_gateway_formats::aggregate::Problem { file: None, reason });
                    }
                    p
                })?;
                let nonce = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos());
                let data = worker.dir.join(format!("{run_id}.{nonce:x}.data"));
                let reads = worker.settings.reads;
                let mut progress = |n: usize| {
                    read.fetch_add(n, Ordering::Relaxed);
                };
                // The values go to a file the gateway creates and moves into
                // place; only the reading happens as `reader` (root mode).
                let tmp = data.with_extension("data.tmp");
                let result = std::fs::File::create(&tmp)
                    .map_err(zarr_gateway_core::Error::from)
                    .and_then(|out| {
                        let run = || {
                            compute::compute_into(
                                &plan,
                                files,
                                source,
                                &data,
                                out,
                                reads,
                                &mut progress,
                            )
                        };
                        match &reader {
                            None => run(),
                            Some(id) => crate::fsid::as_user(id, run).unwrap_or_else(|e| {
                                Err(zarr_gateway_core::Error::other(format!(
                                    "cannot read as {}: {e}",
                                    id.name
                                )))
                            }),
                        }
                    })
                    .and_then(|doc| {
                        std::fs::rename(&tmp, &data)?;
                        Ok(doc)
                    })
                    .and_then(|doc| doc.write(&worker.path(&run_id)))
                    .inspect_err(|_| {
                        let _ = std::fs::remove_file(&tmp);
                    })
                    .map_err(|e| Problems::one(format!("computing failed: {e}")));
                let secs = started.elapsed().as_secs_f64();
                match &result {
                    Ok(()) => tracing::info!("computed {run_id}: ready after {secs:.1} s"),
                    Err(problems) => tracing::info!(
                        "computed {run_id}: failed after {secs:.1} s: {}",
                        problems.list.first().map_or("", |p| p.reason.as_str())
                    ),
                }
                result
            })
            .await;
            this.opened.invalidate(&job_id);
            let mut jobs = this.jobs.lock();
            let failed = |problems| Job::Failed {
                problems,
                total: steps,
                what: Some(what2.clone()),
                at: Instant::now(),
            };
            match result {
                Ok(Ok(())) => {
                    jobs.remove(&job_id);
                }
                Ok(Err(problems)) => {
                    jobs.insert(job_id, failed(problems));
                }
                Err(e) => {
                    let reason = format!("computing failed: {e}");
                    jobs.insert(job_id, failed(Problems::one(reason)));
                }
            }
        });
        true
    }

    /// Keep the stored aggregate at least until `until` (a signed link's
    /// expiry; `None`: for good). Blocking.
    pub fn keep_until(&self, id: &str, until: Option<SystemTime>) {
        let until = until.unwrap_or_else(|| SystemTime::UNIX_EPOCH + Duration::from_secs(1 << 40));
        let path = self.path(id);
        let later = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .is_ok_and(|m| m < until);
        if later {
            let _ = std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|f| f.set_modified(until));
        }
    }

    /// Ids being built now; cleanup leaves them alone.
    fn building(&self) -> HashSet<String> {
        self.jobs
            .lock()
            .iter()
            .filter(|(_, job)| matches!(job, Job::Building { .. }))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Delete what has gone unused too long. Blocking.
    pub fn clean(&self) -> std::io::Result<Vec<String>> {
        if self.settings.keep_unused == 0.0 {
            return Ok(Vec::new());
        }
        let max_age = Duration::from_secs_f64(self.settings.keep_unused * 86_400.0);
        let deleted = cleanup(&self.dir, max_age, SystemTime::now(), &self.building())?;
        for id in &deleted {
            self.opened.invalidate(id);
        }
        Ok(deleted)
    }
}

/// The same stored document: rebuilding writes a new file, while serving
/// only changes the mtime.
fn same_document(a: &FileIdentity, b: &FileIdentity) -> bool {
    (a.dev, a.ino, a.size) == (b.dev, b.ino, b.size)
}

/// Mark a document as used, at most once a day; never moves the mtime back
/// (signed links may have set it into the future).
fn touch(path: &Path, identity: &FileIdentity) {
    let now = SystemTime::now();
    let modified = SystemTime::UNIX_EPOCH
        + Duration::from_nanos(identity.mtime_ns.clamp(0, u64::MAX as i128) as u64);
    if now
        .duration_since(modified)
        .is_ok_and(|age| age > TOUCH_AFTER)
    {
        let _ = std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|f| f.set_modified(now));
    }
}

/// Whether every input of `aggregate` is still the file it was built from.
fn inputs_unchanged(aggregate: &Aggregate) -> bool {
    changed_input(aggregate).is_none()
}

/// The first input of `aggregate` that is not the file it was built from.
fn changed_input(aggregate: &Aggregate) -> Option<&Path> {
    aggregate
        .files
        .iter()
        .find(|f| !FileIdentity::of(&f.path).is_ok_and(|identity| f.matches(&identity)))
        .map(|f| f.path.as_path())
}

/// For a computed dataset, at most every `INPUTS_EVERY`: `Error::Changed`
/// if one of its inputs changed since it was computed. (Aggregates notice
/// that file by file, when they read one.)
fn check_inputs(opened: &Opened) -> Result<()> {
    if opened.aggregate.computed.is_none() {
        return Ok(());
    }
    let mut checked = opened.inputs_checked.lock();
    if checked.elapsed() < INPUTS_EVERY {
        return Ok(());
    }
    if let Some(path) = changed_input(&opened.aggregate) {
        return Err(zarr_gateway_core::Error::Changed(format!(
            "{}: changed since this was computed; ask for it again",
            path.display()
        )));
    }
    *checked = Instant::now();
    Ok(())
}

/// Delete stored aggregates in `dir` whose mtime is older than `max_age`
/// (except those in `building`), with their data files, and temporary
/// files of builds that died. Data files no document refers to go after a
/// day. Returns the ids deleted.
pub fn cleanup(
    dir: &Path,
    max_age: Duration,
    now: SystemTime,
    building: &HashSet<String>,
) -> std::io::Result<Vec<String>> {
    let mut deleted = Vec::new();
    let mut data_files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        let age = now.duration_since(modified).unwrap_or_default();
        // `{id}.{n}.data` and `{id}.{n}.data.tmp`.
        let data_id = name
            .split_once('.')
            .map(|(id, _)| id)
            .filter(|id| is_id(id))
            .map(str::to_string);
        if let Some(id) = name.strip_suffix(".json.tmp").filter(|id| is_id(id)) {
            if age > STALE_TMP && !building.contains(id) {
                let _ = std::fs::remove_file(entry.path());
            }
        } else if let Some(id) = name.strip_suffix(".json").filter(|id| is_id(id)) {
            if age > max_age && !building.contains(id) && std::fs::remove_file(entry.path()).is_ok()
            {
                deleted.push(id.to_string());
            }
        } else if let Some(id) = data_id.clone().filter(|_| name.ends_with(".data.tmp")) {
            if age > STALE_TMP && !building.contains(&id) {
                let _ = std::fs::remove_file(entry.path());
            }
        } else if let Some(id) = data_id.filter(|_| name.ends_with(".data")) {
            data_files.push((name, id, age, entry.path()));
        }
    }
    for (name, id, age, path) in data_files {
        let referenced = Aggregate::read(&dir.join(format!("{id}.json")))
            .ok()
            .and_then(|a| a.computed)
            .is_some_and(|c| c.data == name);
        if !referenced && (deleted.contains(&id) || age > STALE_TMP) && !building.contains(&id) {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        let request = compute::Request {
            variables: vec!["tas".into()],
            time: Some(compute::Per::Month),
            climatology: false,
            area: false,
            range: None,
        };
        let c = computed_id("aggregate:x", &request);
        assert!(is_id(&c));
        assert_ne!(c, computed_id("aggregate:y", &request));
        let files = vec![PathBuf::from("/d/a.nc"), PathBuf::from("/d/b.nc")];
        let id = aggregate_id(&files, "time");
        assert!(is_id(&id));
        assert_eq!(id, aggregate_id(&files, "time"));
        assert_ne!(id, aggregate_id(&files, "member"));
        assert_ne!(id, aggregate_id(&files[..1], "time"));
        assert!(!is_id("../../etc/passwd"));
        assert!(!is_id(&id.to_uppercase()));
    }

    #[test]
    fn cleanup_deletes_data_files_with_their_documents() {
        let dir = tempfile::tempdir().unwrap();
        let id = |c: char| c.to_string().repeat(32);
        let write = |name: &str, text: &str, age_days: u64| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let when = SystemTime::now() - Duration::from_secs(age_days * 86_400);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        };
        let doc = |data: &str| {
            let mut a = Aggregate::from_json(
                r#"{"format": "zarr-gateway aggregate", "version": 1, "concat_dim": "time",
                    "attrs": {}, "files": [], "arrays": []}"#,
            )
            .unwrap();
            a.computed = Some(zarr_gateway_formats::aggregate::Computed {
                description: "mean".into(),
                source: "test".into(),
                data: data.into(),
                request: serde_json::Value::Null,
                dates: Vec::new(),
                labels: Vec::new(),
            });
            a.to_json()
        };
        let (a, b) = (id('a'), id('b'));
        // Unused for 40 days: the document goes, and its data with it.
        write(&format!("{a}.json"), &doc(&format!("{a}.1.data")), 40);
        write(&format!("{a}.1.data"), "", 40);
        // In use: its data stays; an older computation's goes after a day.
        write(&format!("{b}.json"), &doc(&format!("{b}.2.data")), 1);
        write(&format!("{b}.2.data"), "", 1);
        write(&format!("{b}.1.data"), "", 2);
        // Being written, or died writing.
        write(&format!("{b}.3.data.tmp"), "", 0);
        write(&format!("{a}.4.data.tmp"), "", 3);
        let deleted = cleanup(
            dir.path(),
            Duration::from_secs(30 * 86_400),
            SystemTime::now(),
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(deleted, vec![a.clone()]);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![
                format!("{b}.2.data"),
                format!("{b}.3.data.tmp"),
                format!("{b}.json")
            ]
        );
    }

    #[test]
    fn cleanup_deletes_only_old_aggregates() {
        let dir = tempfile::tempdir().unwrap();
        let id = |c: char| c.to_string().repeat(32);
        let write = |name: String, age_days: u64| {
            let path = dir.path().join(name);
            std::fs::write(&path, "{}").unwrap();
            let when = SystemTime::now() - Duration::from_secs(age_days * 86_400);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        };
        write(format!("{}.json", id('a')), 40); // old: goes
        write(format!("{}.json", id('b')), 5); // recent: stays
        write(format!("{}.json", id('c')), 40); // old but being built: stays
        write(format!("{}.json.tmp", id('d')), 2); // dead build: goes
        write("notes.json".into(), 400); // not ours: stays
        let building = HashSet::from([id('c')]);
        let deleted = cleanup(
            dir.path(),
            Duration::from_secs(30 * 86_400),
            SystemTime::now(),
            &building,
        )
        .unwrap();
        assert_eq!(deleted, vec![id('a')]);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![
                format!("{}.json", id('b')),
                format!("{}.json", id('c')),
                "notes.json".to_string()
            ]
        );
    }
}
