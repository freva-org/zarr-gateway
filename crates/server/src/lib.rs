//! HTTP server of zarr-gateway, local mode.
//!
//! Serves every netCDF/HDF5/GRIB file under a set of allowed directories as a
//! Zarr v2 store, addressed by its absolute path with the extension replaced
//! by `.zarr`:
//!
//! ```text
//! GET  /                                         portal (needs ?token=...)
//! GET  /z/{token}/{profile}/{path}.zarr/{key}    Zarr v2 keys of one file
//! GET  /s/{link}/{profile}/{name}.zarr/{key}     the same through a signed link
//! POST /api/links?token=...                      create a signed link
//! POST /api/aggregates?token=...                 join many files into one store
//! GET  /api/aggregates/{id}?token=...            how the join is going
//! POST /api/computed?token=...                   means over time or area
//! GET  /api/computed/{id}?token=...              how the computation is going
//! GET  /api/computed/offer?token=...&path=...    what a file or store offers for that
//! GET  /a/{token}/{profile}/{id}.zarr/{key}      Zarr v2 keys of a joined or computed store
//! GET  /healthz
//! GET /openapi.json                              this API as OpenAPI 3.1
//! GET /docs                                      the same, rendered
//! ```
//!
//! `{path}` is the file's absolute path without the leading slash, e.g.
//! `/z/T/python/work/bb1234/tas.zarr/.zmetadata` for `/work/bb1234/tas.nc`.
//! The `.zarr` suffix marks where the file path ends and the Zarr key begins;
//! `tas.nc.zarr` names the file explicitly when `tas.zarr` is ambiguous.
//! `{profile}` is `python` or `browser`. The token sits in the path rather
//! than a query string because Zarr clients append keys to the base URL.
//! Files under a public prefix need no token (`-` in its place); a signed
//! link (see [`links`]) opens one file for anyone until it expires.

pub mod access;
pub mod aggregates;
pub mod audit;
mod cache;
pub mod callers;
pub mod fsid;
pub mod links;
pub mod net;
mod patterns;
mod portal;

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Extension, Path as UrlPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use zarr_gateway_core::Profile;
use zarr_gateway_core::zarr_v2::encode_chunk;
use zarr_gateway_formats::Allow;
use zarr_gateway_formats::compute;

pub use aggregates::AggregateSettings;
use aggregates::{Aggregates, Status};
pub use cache::DatasetCache;
use callers::Callers;
use links::{Claims, Expiry, LinkKey};
use utoipa::OpenApi;

/// OpenAPI description of the HTTP API, generated from the handlers below.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "zarr-gateway",
        description = "Serves netCDF, HDF5 and GRIB files as Zarr v2 stores, on demand. \
A file is a store at its absolute path with the extension replaced by `.zarr` \
(`/work/tas.nc` -> `/work/tas.zarr`); a Zarr client appends the keys \
(`.zmetadata`, `tas/0.0.0`, ...) to that URL. Local mode: one access token, set in the \
config or printed by `zarr-gateway serve`. Files under public prefixes need no token, \
and signed links open single files for anyone until they expire. Service mode (a gateway \
with callers): the API answers named services only, with `Authorization: Bearer zgc_...` \
(never a token in the URL); requests name the `user` they are for, whose file \
permissions are checked; data is read only through signed links; `/z/`, `/a/`, the \
portal and `/api/patterns` are off.",
        license(name = "MIT", identifier = "MIT"),
    ),
    paths(
        zarr_path,
        aggregate_path,
        link_path,
        create_link,
        create_aggregate,
        preview_patterns,
        aggregate_status,
        create_computed,
        computed_status,
        computed_offer,
        portal_page,
        healthz
    ),
    modifiers(&CallerAuth),
    tags(
        (name = "zarr", description = "Zarr v2 stores, one per file"),
        (name = "aggregates", description = "Many files joined into one store"),
        (name = "computed", description = "Means over time and area of a joined store or a file, stored as a store of their own"),
        (name = "links", description = "Signed links that open one file or aggregate for anyone until they expire"),
        (name = "portal", description = "Pages for people"),
    )
)]
pub struct ApiDoc;

/// The `caller` security scheme: caller tokens of service mode.
struct CallerAuth;

impl utoipa::Modify for CallerAuth {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};
        let mut bearer = Http::new(HttpAuthScheme::Bearer);
        bearer.bearer_format = Some("zgc_<64 hex>".into());
        bearer.description = Some(
            "Service mode: a caller token, made with `zarr-gateway caller-token NAME`. \
             Local mode takes the `token` query parameter instead."
                .into(),
        );
        openapi
            .components
            .get_or_insert_with(Default::default)
            .add_security_scheme("caller", SecurityScheme::Http(bearer));
    }
}

/// The OpenAPI description as pretty-printed JSON.
pub fn openapi_json() -> String {
    ApiDoc::openapi()
        .to_pretty_json()
        .expect("the OpenAPI description serialises")
}

const DOCS_PAGE: &str = include_str!("docs.html");

/// Path segment used in place of the token when the server runs without one.
pub const NO_TOKEN: &str = "-";

#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Directories whose files may be served.
    pub roots: Vec<PathBuf>,
    /// Prefixes anyone may read without a token; each inside one of `roots`.
    pub public: Vec<PathBuf>,
    /// Access token of local mode; `None` only when bound to loopback.
    pub token: Option<String>,
    /// Named callers. Any caller turns on service mode: the API takes
    /// caller tokens instead of `token`, and data is read only through
    /// signed links.
    pub callers: Callers,
    /// Service mode: users below this uid (root, system accounts) are
    /// refused.
    pub min_uid: u32,
    /// Peers allowed to connect; empty: any. Required in service mode.
    pub allow_from: Vec<net::Net>,
    /// TLS certificate and key; `None`: plain HTTP.
    pub tls: Option<net::TlsSettings>,
    /// Set when the gateway runs as root (service mode only): files are
    /// read as the user each request is for.
    pub root: Option<RootSettings>,
    /// Signed links.
    pub links: LinkSettings,
    /// How chunks are encoded when they cannot be passed through.
    pub encoding: zarr_gateway_core::EncodingOptions,
    /// Joining many files into one store.
    pub aggregates: AggregateSettings,
}

/// Settings for signed links.
#[derive(Clone)]
pub struct LinkSettings {
    /// Whether the token holder may create links (and whether links work).
    pub allow_public: bool,
    /// Used when a link request gives no expiry.
    pub default_expiry: Expiry,
    /// No link may live longer; also enforced for links made earlier.
    pub max_expiry: Expiry,
    /// HMAC key; required when `allow_public` is set.
    pub key: Option<Vec<u8>>,
}

impl Default for LinkSettings {
    fn default() -> Self {
        Self {
            allow_public: false,
            default_expiry: Expiry::Days(7.0),
            max_expiry: Expiry::Days(30.0),
            key: None,
        }
    }
}

impl std::fmt::Debug for LinkSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkSettings")
            .field("allow_public", &self.allow_public)
            .field("default_expiry", &self.default_expiry)
            .field("max_expiry", &self.max_expiry)
            .field("key", &self.key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl LinkSettings {
    /// Check the settings on their own: expiries consistent, key present
    /// and long enough when links are on.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.default_expiry.within(self.max_expiry),
            "links.default_expiry ({}) is longer than links.max_expiry ({})",
            self.default_expiry,
            self.max_expiry
        );
        if self.allow_public {
            let key = self
                .key
                .clone()
                .ok_or_else(|| anyhow::anyhow!("links.allow_public needs a key"))?;
            LinkKey::new(key).map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }
}

/// The URL paths of a signed link: (browser, python). The last segment is
/// the file's store name (`tas.nc` -> `tas.zarr`), for people and for
/// clients that look for the suffix.
pub fn link_urls(link: &str, file: &Path) -> (String, String) {
    let name = file
        .file_name()
        .map(|n| encode_segment(&store_name(&n.to_string_lossy())))
        .unwrap_or_else(|| "data.zarr".into());
    let url = |profile: &str| format!("/s/{link}/{profile}/{name}");
    (url("browser"), url("python"))
}

/// Percent-encode one URL path segment.
pub fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A directory the gateway may serve from.
#[derive(Clone, Debug)]
pub struct Root {
    /// As given, made absolute with `.` and `..` removed: the form users type.
    pub given: PathBuf,
    /// With symlinks resolved: every served file must end up under one of these.
    pub canonical: PathBuf,
}

impl Root {
    pub fn new(dir: &Path) -> anyhow::Result<Self> {
        let canonical = dir
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("cannot open {}: {e}", dir.display()))?;
        anyhow::ensure!(canonical.is_dir(), "{} is not a directory", dir.display());
        Ok(Self {
            given: normalize(&std::path::absolute(dir)?),
            canonical,
        })
    }
}

/// Remove `.` and `..` from an absolute path without touching the disk.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// File extensions a `NAME.zarr` store name may stand for.
pub const DATA_EXTENSIONS: &[&str] = &[
    "nc", "nc4", "netcdf", "cdf", "h5", "hdf5", "he5", "hdf", "grib2", "grb2", "grib", "grb",
    "json", "parq", "parquet",
];

/// The name of a file's Zarr store: its name with a known extension
/// replaced by `.zarr`, or `.zarr` appended to any other name.
pub fn store_name(file_name: &str) -> String {
    let stem = file_name
        .rsplit_once('.')
        .filter(|(stem, ext)| {
            !stem.is_empty() && DATA_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
        })
        .map_or(file_name, |(stem, _)| stem);
    format!("{stem}.zarr")
}

/// What a store name resolved to.
#[derive(Clone, Debug)]
enum Found {
    None,
    One(PathBuf),
    Several(Vec<String>),
}

/// Look for the file behind `dir/stem.zarr`: `stem` itself, or `stem` with
/// one of the known extensions. Several names for the same file (symlinks)
/// count once.
fn find_store_file(dir: &Path, stem: &str) -> Found {
    let names = std::iter::once(stem.to_string())
        .chain(DATA_EXTENSIONS.iter().map(|ext| format!("{stem}.{ext}")));
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for name in names {
        // A cheap stat first; most candidates do not exist. Directories
        // count only as Parquet references.
        let candidate = dir.join(&name);
        let Ok(meta) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !(meta.is_file()
            || (meta.is_dir() && zarr_gateway_formats::kerchunk::is_parquet_store(&candidate)))
        {
            continue;
        }
        let Ok(full) = candidate.canonicalize() else {
            continue;
        };
        if !files.iter().any(|(_, f)| *f == full) {
            files.push((name, full));
        }
    }
    match files.len() {
        0 => Found::None,
        1 => Found::One(files.remove(0).1),
        _ => Found::Several(files.into_iter().map(|(name, _)| name).collect()),
    }
}

/// How long a store name stays resolved before the file system is asked
/// again; the same window as for reopening changed files.
const STORE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

struct Links {
    key: Option<LinkKey>,
    default_expiry: Expiry,
    max_expiry: Expiry,
}

struct AppState {
    roots: Vec<Root>,
    public: Vec<Root>,
    token: Option<String>,
    /// Not empty in service mode.
    callers: Callers,
    /// Looks up the users callers name.
    users: access::Users,
    /// Where audit lines go (service mode).
    audit: audit::Sink,
    /// Peers allowed to connect; empty: any.
    allow_from: Vec<net::Net>,
    /// Set when running as root: reading as users.
    root: Option<RootMode>,
    links: Links,
    cache: DatasetCache,
    /// Store path in the URL -> file, for a few seconds.
    stores: moka::sync::Cache<String, Found>,
    /// `None` when aggregates are off.
    aggregates: Option<Arc<Aggregates>>,
}

fn store_cache() -> moka::sync::Cache<String, Found> {
    moka::sync::Cache::builder()
        .max_capacity(10_000)
        .time_to_live(STORE_TTL)
        .build()
}

/// Which files kerchunk references may read: files under the served
/// directories, and for a reference store under a public prefix only files
/// under public prefixes. Otherwise a reference file in a public directory
/// could publish anything else the gateway serves, or anything its account
/// can read, such as its own configuration.
fn reference_rule(
    roots: &[Root],
    public: &[Root],
) -> impl Fn(&Path) -> Allow + Send + Sync + use<> {
    let served: Vec<PathBuf> = roots.iter().map(|r| r.canonical.clone()).collect();
    let open: Vec<PathBuf> = public.iter().map(|r| r.canonical.clone()).collect();
    move |store: &Path| {
        let (dirs, what) = if open.iter().any(|p| store.starts_with(p)) {
            (open.clone(), "public directories")
        } else {
            (served.clone(), "served directories")
        };
        Allow::new(move |path: &Path| {
            let full = path.canonicalize()?;
            if dirs.iter().any(|d| full.starts_with(d)) {
                Ok(full)
            } else {
                Err(zarr_gateway_core::Error::forbidden(format!(
                    "reference to {}, which is outside the {what}",
                    path.display()
                )))
            }
        })
    }
}

/// Which files aggregates may read: files under the served directories.
fn served_rule(roots: &[Root]) -> Allow {
    let served: Vec<PathBuf> = roots.iter().map(|r| r.canonical.clone()).collect();
    Allow::new(move |path: &Path| {
        let full = path.canonicalize()?;
        if served.iter().any(|d| full.starts_with(d)) {
            Ok(full)
        } else {
            Err(zarr_gateway_core::Error::forbidden(format!(
                "{} is outside the served directories",
                path.display()
            )))
        }
    })
}

/// Delete unused aggregates at start and every hour, on the current
/// runtime (none in tests that only build the router).
fn spawn_cleanup(aggregates: Arc<Aggregates>) {
    if aggregates.settings.keep_unused == 0.0 {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(async move {
        let mut every = tokio::time::interval(std::time::Duration::from_secs(3_600));
        loop {
            every.tick().await;
            let worker = aggregates.clone();
            match tokio::task::spawn_blocking(move || worker.clean()).await {
                Ok(Ok(deleted)) if !deleted.is_empty() => {
                    tracing::info!("deleted {} unused aggregates", deleted.len());
                }
                Ok(Err(e)) => tracing::warn!("cleaning up aggregates: {e}"),
                _ => {}
            }
        }
    });
}

/// The status for an error describing or reading a dataset.
fn dataset_status(e: &zarr_gateway_core::Error, otherwise: StatusCode) -> StatusCode {
    match e {
        zarr_gateway_core::Error::Forbidden(_) => StatusCode::FORBIDDEN,
        zarr_gateway_core::Error::Changed(_) => StatusCode::CONFLICT,
        _ => otherwise,
    }
}

/// Build the router for `config`.
pub fn router(config: Config) -> anyhow::Result<Router> {
    anyhow::ensure!(!config.roots.is_empty(), "no directory to serve");
    let roots = config
        .roots
        .iter()
        .map(|d| Root::new(d))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut public = Vec::new();
    for prefix in &config.public {
        let prefix = Root::new(prefix)?;
        anyhow::ensure!(
            roots
                .iter()
                .any(|r| prefix.canonical.starts_with(&r.canonical)),
            "public prefix {} is not inside a served directory",
            prefix.given.display()
        );
        public.push(prefix);
    }
    config.links.validate()?;
    let service = !config.callers.is_empty();
    anyhow::ensure!(
        !service || config.token.is_none(),
        "a token and callers exclude each other: local mode has one token, \
         service mode has callers"
    );
    let root = match &config.root {
        None => None,
        Some(settings) => Some(root_mode(settings, &config.callers, config.min_uid)?),
    };
    anyhow::ensure!(
        !service || !config.allow_from.is_empty(),
        "service mode needs `allow_from`: the addresses of the proxies and services \
         that call the gateway"
    );
    anyhow::ensure!(
        !service || config.links.allow_public,
        "service mode needs signed links (data is read only through them): \
         give the [links] section a key"
    );
    let key = match (config.links.allow_public, config.links.key) {
        (true, Some(key)) => Some(LinkKey::new(key).map_err(anyhow::Error::msg)?),
        _ => None,
    };
    let rule = reference_rule(&roots, &public);
    let aggregates = match config.aggregates.dir {
        Some(_) => {
            let open: Vec<PathBuf> = public.iter().map(|r| r.canonical.clone()).collect();
            let is_public = move |path: &Path| {
                path.canonicalize()
                    .is_ok_and(|full| open.iter().any(|d| full.starts_with(d)))
            };
            let aggregates = Arc::new(Aggregates::new(
                config.aggregates.clone(),
                served_rule(&roots),
                Box::new(is_public),
                config.encoding,
            )?);
            spawn_cleanup(aggregates.clone());
            Some(aggregates)
        }
        None => None,
    };
    let state = Arc::new(AppState {
        roots,
        public,
        token: config.token,
        callers: config.callers,
        users: access::Users::new(config.min_uid),
        audit: audit::Sink::from_env(),
        allow_from: config.allow_from,
        root,
        links: Links {
            key,
            default_expiry: config.links.default_expiry,
            max_expiry: config.links.max_expiry,
        },
        cache: DatasetCache::new(config.encoding).with_allow(rule),
        stores: store_cache(),
        aggregates,
    });
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::HEAD, Method::OPTIONS, Method::POST])
        .allow_headers(Any)
        .allow_private_network(true)
        .expose_headers([header::ETAG, header::CONTENT_LENGTH]);
    let common = Router::new()
        .route("/healthz", get(healthz))
        .route("/openapi.json", get(openapi))
        .route("/docs", get(|| async { Html(DOCS_PAGE) }))
        .route("/s/{link}/{profile}/{*rest}", get(link_path))
        .route("/api/links", post(create_link))
        .route("/api/aggregates", post(create_aggregate))
        .route("/api/aggregates/{id}", get(aggregate_status))
        .route("/api/computed", post(create_computed))
        .route("/api/computed/offer", get(computed_offer))
        .route("/api/computed/{id}", get(computed_status));
    let app = if state.callers.is_empty() {
        common
            .route("/", get(portal_page))
            .route("/z/{token}/{profile}/{*path}", get(zarr_path))
            .route("/a/{token}/{profile}/{*path}", get(aggregate_path))
            .route("/api/patterns", post(preview_patterns))
    } else {
        // Service mode: no URL holds a token, and directories are not
        // listed for anyone. Clear 404s instead of empty ones.
        common
            .route("/", get(not_in_service_mode))
            .route("/z/{*rest}", get(not_in_service_mode))
            .route("/a/{*rest}", get(not_in_service_mode))
            .route("/api/patterns", post(not_in_service_mode))
    };
    Ok(app
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            audit_requests,
        ))
        .layer(cors)
        .layer(TraceLayer::new_for_http().make_span_with(RequestSpan))
        // Outermost: refused peers get nothing else.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            allow_peers,
        ))
        .with_state(state))
}

/// The span of a request in the log (at debug): method and path, with the
/// token or signed link in the path and any `token=` in the query hidden,
/// since logs are often kept and read more widely than the gateway's config.
#[derive(Clone, Copy)]
struct RequestSpan;

impl<B> tower_http::trace::MakeSpan<B> for RequestSpan {
    fn make_span(&mut self, request: &axum::http::Request<B>) -> tracing::Span {
        tracing::debug_span!(
            "request",
            method = %request.method(),
            path = %hide_secrets(request.uri()),
            caller = tracing::field::Empty,
        )
    }
}

/// `uri` with secrets replaced by `***`: the token in `/z/TOKEN/...` and
/// `/a/TOKEN/...` (not `-`, the public form), the signed link in
/// `/s/LINK/...`, and the value of `token=` in the query.
fn hide_secrets(uri: &axum::http::Uri) -> String {
    let mut parts: Vec<&str> = uri.path().split('/').collect();
    if parts.len() > 2 && matches!(parts[1], "z" | "a" | "s") && parts[2] != "-" {
        parts[2] = "***";
    }
    let mut shown = parts.join("/");
    if let Some(query) = uri.query() {
        let pairs: Vec<&str> = query
            .split('&')
            .map(|pair| {
                if pair.starts_with("token=") {
                    "token=***"
                } else {
                    pair
                }
            })
            .collect();
        shown.push('?');
        shown.push_str(&pairs.join("&"));
    }
    shown
}

/// Serve until SIGINT or SIGTERM (see [`signals`]), then finish open
/// requests; reload TLS on SIGHUP.
pub async fn serve(
    config: Config,
    listener: tokio::net::TcpListener,
    signals: Signals,
) -> anyhow::Result<()> {
    let Signals {
        interrupt,
        terminate,
        hangup,
    } = signals;
    let shutdown = shutdown_on(interrupt, terminate);
    let tls = config.tls.clone();
    let app = router(config)?;
    let Some(tls) = tls else {
        reload_on(hangup, None);
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<net::PeerAddr>(),
        )
        .with_graceful_shutdown(shutdown)
        .await?;
        return Ok(());
    };
    let acceptor = Arc::new(parking_lot::RwLock::new(net::acceptor(&tls)?));
    reload_on(hangup, Some((tls, acceptor.clone())));
    axum::serve(
        net::TlsListener::new(listener, acceptor)?,
        app.into_make_service_with_connect_info::<net::PeerAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await?;
    Ok(())
}

/// On SIGHUP, load the TLS certificate and key again (after a renewal);
/// a failed reload keeps the current ones. Without TLS, SIGHUP is ignored
/// rather than ending the gateway (its default action).
fn reload_on(
    mut hangup: tokio::signal::unix::Signal,
    tls: Option<(
        net::TlsSettings,
        Arc<parking_lot::RwLock<tokio_rustls::TlsAcceptor>>,
    )>,
) {
    tokio::spawn(async move {
        while hangup.recv().await.is_some() {
            let Some((settings, acceptor)) = &tls else {
                tracing::info!("SIGHUP: nothing to reload (no TLS)");
                continue;
            };
            let settings = settings.clone();
            match tokio::task::spawn_blocking(move || net::acceptor(&settings)).await {
                Ok(Ok(new)) => {
                    *acceptor.write() = new;
                    tracing::info!("SIGHUP: TLS certificate and key reloaded");
                }
                Ok(Err(e)) => {
                    tracing::error!("SIGHUP: keeping the current TLS certificate: {e:#}");
                }
                Err(e) => tracing::error!("SIGHUP: reload failed: {e}"),
            }
        }
    });
}

/// The signals the gateway handles: SIGINT and SIGTERM stop it (systemd
/// stops a unit with SIGTERM, whose default action would end the process
/// without finishing open requests), SIGHUP reloads TLS. Their handlers are
/// installed when this is called, not when they are first waited for, so
/// call it before announcing that the gateway is up. Needs a tokio runtime.
pub struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

/// Install the handlers; see [`Signals`].
pub fn signals() -> std::io::Result<Signals> {
    use tokio::signal::unix::{SignalKind, signal};
    Ok(Signals {
        interrupt: signal(SignalKind::interrupt())?,
        terminate: signal(SignalKind::terminate())?,
        hangup: signal(SignalKind::hangup())?,
    })
}

async fn shutdown_on(
    mut interrupt: tokio::signal::unix::Signal,
    mut terminate: tokio::signal::unix::Signal,
) {
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    tracing::info!("shutting down");
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// Root mode: reading files as users.
#[derive(Clone, Debug, PartialEq)]
pub struct RootSettings {
    /// Whom callers that name no user (`per_user = false`) read as.
    pub public_user: Option<String>,
    /// How long a user's access to a file or aggregate, checked by the
    /// kernel, holds before a link checks it again.
    pub recheck: Duration,
}

impl Default for RootSettings {
    fn default() -> Self {
        Self {
            public_user: None,
            recheck: Duration::from_secs(60),
        }
    }
}

/// Root mode, running.
struct RootMode {
    public: Option<Arc<access::Identity>>,
    recheck: Duration,
    /// (uid, linked path or aggregate) → when the kernel last said yes.
    granted: parking_lot::Mutex<std::collections::HashMap<(u32, String), Instant>>,
}

/// Who made an API request.
#[derive(Clone, Debug, PartialEq)]
enum Who {
    /// The holder of local mode's token (or anyone, without a token).
    Local,
    /// A named caller, in service mode.
    Caller(Arc<callers::Caller>),
}

impl Who {
    /// The user a request is for, checked against who is calling: local
    /// mode names no users; a caller that works for users must name one, a
    /// caller that doesn't may not.
    fn user(&self, user: Option<&str>) -> Result<Option<String>, Box<Response>> {
        let refuse = |msg: String| Err(Box::new(error(StatusCode::BAD_REQUEST, msg)));
        match (self, user) {
            (Who::Local, None) => Ok(None),
            (Who::Local, Some(_)) => {
                refuse("`user` is for gateways in service mode; this one has one token".into())
            }
            (Who::Caller(c), None) if c.per_user => refuse(format!(
                "caller {} works for users: name the user (`user`) the request is for",
                c.name
            )),
            (Who::Caller(c), Some(_)) if !c.per_user => refuse(format!(
                "caller {} does not work for users (per_user = false): leave out `user`",
                c.name
            )),
            (Who::Caller(_), None) => Ok(None),
            (Who::Caller(_), Some(u)) if callers::valid_user(u) => Ok(Some(u.to_string())),
            (Who::Caller(_), Some(u)) => refuse(format!(
                "not a user name: {:?}",
                u.chars().take(64).collect::<String>()
            )),
        }
    }

    /// Record the caller in an audit note.
    fn note(&self, note: &audit::Note) {
        if let Who::Caller(c) = self {
            note.caller(&c.name);
        }
    }

    /// The link claims for a link this caller makes for `user`.
    fn claims(&self, claims: Claims, user: Option<&str>, shared: bool) -> Claims {
        match self {
            Who::Local => claims,
            Who::Caller(c) => claims.for_caller(&c.name, user, shared),
        }
    }
}

impl AppState {
    /// Who is calling the API: in local mode the `token` query parameter,
    /// in service mode an `Authorization: Bearer` caller token. A token in
    /// the query is refused in service mode, so caller tokens never end up
    /// in URLs and access logs.
    fn authorize(
        &self,
        headers: &HeaderMap,
        query: &std::collections::HashMap<String, String>,
    ) -> Result<Who, Box<Response>> {
        if self.callers.is_empty() {
            return if self.token_ok(query.get("token").map(String::as_str)) {
                Ok(Who::Local)
            } else {
                Err(Box::new(unauthorized()))
            };
        }
        if query.contains_key("token") {
            return Err(Box::new(error(
                StatusCode::BAD_REQUEST,
                "this gateway takes caller tokens in an `Authorization: Bearer` header, \
                 never in the URL",
            )));
        }
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(callers::bearer);
        match token.and_then(|t| self.callers.find(t)) {
            Some(caller) => {
                tracing::Span::current().record("caller", caller.name.as_str());
                Ok(Who::Caller(caller))
            }
            None => {
                let mut response = error(StatusCode::UNAUTHORIZED, "missing or wrong caller token");
                response
                    .headers_mut()
                    .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                Err(Box::new(response))
            }
        }
    }

    fn token_ok(&self, given: Option<&str>) -> bool {
        match (&self.token, given) {
            (None, Some(t)) => t == NO_TOKEN || t.is_empty(),
            (None, None) => true,
            (Some(expected), Some(t)) => constant_time_eq(expected, t),
            (Some(_), None) => false,
        }
    }

    /// Split the URL path after the profile into a served file and a Zarr
    /// key: `work/run1/tas.zarr/tas/0.0.0` is the file `/work/run1/tas.nc`
    /// (or `tas.grib2`, `tas.h5`, ...) and the key `tas/0.0.0`.
    ///
    /// A store segment `NAME.zarr` stands for `NAME` with one of the known
    /// extensions, or for `NAME` itself, which covers files without an
    /// extension and the explicit form `tas.nc.zarr`. If more than one of
    /// those files exists the name is ambiguous (409) and the explicit form
    /// is needed. The first segment ending in `.zarr` that names a file
    /// wins, so directories called `*.zarr` work. Everything that does not
    /// end up under an allowed directory (`..`, symlinks pointing outside)
    /// is refused with 403, whether it exists or not, so the gateway cannot
    /// be used to probe for files elsewhere.
    fn resolve(&self, path: &str) -> Result<(PathBuf, String), (StatusCode, String)> {
        let forbidden = || {
            (
                StatusCode::FORBIDDEN,
                "path is not under a served directory".to_string(),
            )
        };
        let path = path.strip_suffix('/').unwrap_or(path);
        let segments: Vec<&str> = path.split('/').collect();
        if segments
            .iter()
            .any(|s| s.is_empty() || *s == "." || *s == "..")
        {
            return Err(forbidden());
        }
        let mut named = false;
        let mut inside = false;
        for (i, segment) in segments.iter().enumerate() {
            let Some(stem) = segment.strip_suffix(".zarr").filter(|s| !s.is_empty()) else {
                continue;
            };
            named = true;
            let mut dir = PathBuf::from("/");
            dir.extend(&segments[..i]);
            if !self.lexically_inside(&dir.join(stem)) {
                continue;
            }
            inside = true;
            let store = segments[..=i].join("/");
            let found = self.stores.get_with(store, || find_store_file(&dir, stem));
            match found {
                Found::None => continue,
                Found::One(full) => {
                    if !self.roots.iter().any(|r| full.starts_with(&r.canonical)) {
                        return Err(forbidden());
                    }
                    return Ok((full, segments[i + 1..].join("/")));
                }
                Found::Several(names) => {
                    return Err((
                        StatusCode::CONFLICT,
                        format!(
                            "{segment} could be any of {}; use the full file name, e.g. {}.zarr",
                            names.join(", "),
                            names[0]
                        ),
                    ));
                }
            }
        }
        if !named {
            Err((
                StatusCode::NOT_FOUND,
                "expected /z/{token}/{profile}/{absolute path without extension}.zarr/{key}"
                    .to_string(),
            ))
        } else if inside {
            Err((StatusCode::NOT_FOUND, "no such file".to_string()))
        } else {
            Err(forbidden())
        }
    }

    fn lexically_inside(&self, path: &Path) -> bool {
        self.roots
            .iter()
            .any(|r| path.starts_with(&r.given) || path.starts_with(&r.canonical))
    }

    /// Whether a URL path (after the profile) points under a public prefix,
    /// judged from the text alone.
    fn lexically_public(&self, url_path: &str) -> bool {
        let path = Path::new("/").join(url_path);
        self.public
            .iter()
            .any(|r| path.starts_with(&r.given) || path.starts_with(&r.canonical))
    }

    /// Whether a resolved file lies under a public prefix.
    fn is_public(&self, file: &Path) -> bool {
        self.public.iter().any(|r| file.starts_with(&r.canonical))
    }

    /// Resolve an absolute file path and check it is a file under a served
    /// directory.
    fn check_file(&self, path: &Path) -> Result<PathBuf, (StatusCode, String)> {
        if !path.is_absolute() || !self.lexically_inside(&normalize(path)) {
            return Err((
                StatusCode::FORBIDDEN,
                "path is not under a served directory".into(),
            ));
        }
        let full = path
            .canonicalize()
            .ok()
            .filter(|f| zarr_gateway_formats::is_store_path(f))
            .ok_or((StatusCode::NOT_FOUND, "no such file".to_string()))?;
        if !self.roots.iter().any(|r| full.starts_with(&r.canonical)) {
            return Err((
                StatusCode::FORBIDDEN,
                "path is not under a served directory".into(),
            ));
        }
        Ok(full)
    }

    /// A checker for what `user` may read; `None` when no user is named.
    /// Blocking (NSS).
    ///
    /// As root every request reads as someone: the user, or for callers
    /// that name none the public user. The kernel then decides.
    fn checker(&self, user: Option<&str>) -> Result<Option<access::Checker>, (StatusCode, String)> {
        let Some(user) = user else {
            return match &self.root {
                None => Ok(None),
                Some(RootMode {
                    public: Some(id), ..
                }) => Ok(Some(access::Checker::kernel(id.clone()))),
                Some(_) => Err((
                    StatusCode::FORBIDDEN,
                    "this gateway reads as users and has no public_user for requests without one"
                        .into(),
                )),
            };
        };
        match self.users.get(user) {
            Ok(id) if self.root.is_some() => Ok(Some(access::Checker::kernel(id))),
            Ok(id) => Ok(Some(access::Checker::new(id))),
            Err(e @ access::UserRefused::Lookup(_)) => {
                Err((StatusCode::SERVICE_UNAVAILABLE, format!("user {user}: {e}")))
            }
            Err(e) => Err((StatusCode::FORBIDDEN, format!("user {user}: {e}"))),
        }
    }

    /// Whom to read files as for `user` (root mode), `None` otherwise.
    /// Blocking (NSS).
    fn reader(
        &self,
        user: Option<&str>,
    ) -> Result<Option<Arc<access::Identity>>, (StatusCode, String)> {
        Ok(self.checker(user)?.and_then(|c| c.reader()))
    }

    /// [`check_file`](Self::check_file), and with a user named, whether
    /// that user may read the file. For a named user a missing file is
    /// refused like an unreadable one, so the answer does not tell whether
    /// a file the user cannot see exists. Blocking.
    fn check_file_for(
        &self,
        path: &Path,
        checker: Option<&mut access::Checker>,
    ) -> Result<PathBuf, (StatusCode, String)> {
        let Some(checker) = checker else {
            return self.check_file(path);
        };
        let refused = |checker: &access::Checker| {
            (
                StatusCode::FORBIDDEN,
                format!("user {} cannot read this file", checker.user().name),
            )
        };
        // As root, even resolving the path happens as the user.
        let found = checker
            .run(|| self.check_file(path))
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        match found {
            Ok(file) if checker.may_read(&file) => Ok(file),
            Ok(_) => Err(refused(checker)),
            Err((StatusCode::NOT_FOUND, _)) => Err(refused(checker)),
            Err(other) => Err(other),
        }
    }

    /// With a user named: whether the user may read every one of `files`
    /// (canonical paths, such as an aggregate's inputs). Blocking.
    fn check_inputs<'a>(
        &self,
        checker: Option<&mut access::Checker>,
        files: impl IntoIterator<Item = &'a Path>,
    ) -> Result<(), Rejection> {
        let Some(checker) = checker else {
            return Ok(());
        };
        let denied: Vec<FileProblem> = files
            .into_iter()
            .filter(|f| !checker.may_read(f))
            .map(|f| FileProblem {
                file: Some(f.display().to_string()),
                reason: "not readable for this user".into(),
            })
            .collect();
        if denied.is_empty() {
            return Ok(());
        }
        Err((
            StatusCode::FORBIDDEN,
            format!(
                "user {} cannot read {} of the files",
                checker.user().name,
                denied.len()
            ),
            denied,
        ))
    }

    /// How long a new link lives. Local mode: as asked, else
    /// `links.default_expiry`, at most `links.max_expiry`. Service mode: by
    /// the caller's lifetimes for the class of link; never only for public
    /// data, which the caller of this checks once it knows the data.
    fn link_expiry(
        &self,
        who: &Who,
        asked: Option<f64>,
        shared: bool,
    ) -> Result<Expiry, Box<Response>> {
        let bad = |msg: String| Box::new(error(StatusCode::BAD_REQUEST, msg));
        let asked = asked.map(Expiry::from_days).transpose().map_err(bad)?;
        let (lifetimes, what) = match who {
            Who::Local if shared => {
                return Err(bad("shared links are for gateways in service mode".into()));
            }
            Who::Local => (
                callers::Lifetimes {
                    default: self.links.default_expiry,
                    max: self.links.max_expiry,
                },
                "this gateway allows".to_string(),
            ),
            Who::Caller(c) if shared => match c.shared_links {
                Some(lifetimes) => (
                    lifetimes,
                    format!("caller {} may make shared links for", c.name),
                ),
                None => {
                    return Err(Box::new(error(
                        StatusCode::FORBIDDEN,
                        format!("caller {} may not make shared links", c.name),
                    )));
                }
            },
            Who::Caller(c) => (
                c.user_links,
                format!("caller {} may make links for", c.name),
            ),
        };
        let expiry = asked.unwrap_or(lifetimes.default);
        let service_never = expiry == Expiry::Never && matches!(who, Who::Caller(_));
        if !service_never && !expiry.within(lifetimes.max) {
            return Err(bad(format!(
                "expiry {expiry} is longer than {what} ({})",
                lifetimes.max
            )));
        }
        Ok(expiry)
    }

    /// Whether a link of service mode still fits its caller: the caller is
    /// still configured, the class of link still allowed, its lifetime
    /// within the caller's current maximum (so lowering a maximum also
    /// cuts off links made before). A link that never expires must still
    /// lead to public data, which the caller of this checks.
    fn link_still_valid(&self, claims: &Claims) -> Result<(), (StatusCode, &'static str)> {
        let caller = claims
            .k
            .as_deref()
            .and_then(|k| self.callers.get(k))
            .ok_or((StatusCode::FORBIDDEN, "invalid link"))?;
        if claims.e.is_none() {
            return Ok(());
        }
        let lifetimes = if claims.s {
            caller.shared_links.ok_or((
                StatusCode::GONE,
                "this link's caller may no longer make shared links",
            ))?
        } else {
            caller.user_links
        };
        if !claims.lifetime_within(lifetimes.max) {
            return Err((
                StatusCode::GONE,
                "this link outlives its caller's maximum expiry",
            ));
        }
        Ok(())
    }

    /// Root mode: whom a link of `user` (`None`: the public user) for
    /// `linked` (a path, or an aggregate claim) reads as, after the kernel
    /// confirmed, at most every `recheck`, that this identity still may
    /// read it (the file, or every input of the aggregate). `None` outside
    /// root mode. Blocking.
    fn link_reader(
        &self,
        user: Option<&str>,
        linked: &str,
    ) -> Result<Option<Arc<access::Identity>>, (StatusCode, String)> {
        let Some(root) = &self.root else {
            return Ok(None);
        };
        let Some(mut checker) = self.checker(user)? else {
            return Ok(None);
        };
        let key = (checker.user().uid, linked.to_string());
        if root
            .granted
            .lock()
            .get(&key)
            .is_some_and(|at| at.elapsed() < root.recheck)
        {
            return Ok(checker.reader());
        }
        let name = checker.user().name.clone();
        let refused = || {
            (
                StatusCode::FORBIDDEN,
                format!("user {name} can no longer read this link's data"),
            )
        };
        if let Some(id) = linked.strip_prefix(aggregates::LINK_CLAIM) {
            let Some(aggregates) = &self.aggregates else {
                return Err(refused());
            };
            if let Ok(Status::Ready(opened)) = aggregates.status(id) {
                self.check_inputs(
                    Some(&mut checker),
                    opened.aggregate.files.iter().map(|f| f.path.as_path()),
                )
                .map_err(|_| refused())?;
            } else {
                // Not ready: serving answers that; nothing to grant yet.
                return Ok(checker.reader());
            }
        } else {
            self.check_file_for(Path::new(linked), Some(&mut checker))
                .map_err(|_| refused())?;
        }
        let mut granted = root.granted.lock();
        if granted.len() >= 100_000 {
            granted.clear();
        }
        granted.insert(key, Instant::now());
        Ok(checker.reader())
    }

    /// The link key, if links are enabled.
    fn link_key(&self) -> Result<&LinkKey, (StatusCode, String)> {
        self.links.key.as_ref().ok_or((
            StatusCode::FORBIDDEN,
            "links are disabled on this gateway".into(),
        ))
    }
}

/// Liveness check.
#[utoipa::path(
    get,
    path = "/healthz",
    tag = "portal",
    responses((status = 200, description = "The server is up", body = String, example = "ok"))
)]
async fn healthz() -> &'static str {
    "ok"
}

/// Refuses peers outside `allow_from`, before anything else looks at the
/// request. The TCP peer counts, never a forwarded-for header.
async fn allow_peers(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: axum::middleware::Next,
) -> Response {
    if state.allow_from.is_empty() {
        return next.run(request).await;
    }
    let peer = request
        .extensions()
        .get::<ConnectInfo<net::PeerAddr>>()
        .map(|c| c.0.0.ip());
    match peer {
        Some(ip) if net::allowed(&state.allow_from, ip) => next.run(request).await,
        _ => {
            let reason = "not allowed from this address";
            if !state.callers.is_empty() {
                let note = audit::Note::default();
                note.event("connect");
                note.path(request.uri().path());
                if let Some(line) = note.line(links::now(), peer, 403, Some(reason)) {
                    state.audit.write(&line, true);
                }
            }
            error(StatusCode::FORBIDDEN, reason)
        }
    }
}

/// Set up reading as users (root mode).
fn root_mode(settings: &RootSettings, callers: &Callers, min_uid: u32) -> anyhow::Result<RootMode> {
    anyhow::ensure!(
        !callers.is_empty(),
        "as root only in service mode: every file is then read as the user a caller names"
    );
    fsid::init().map_err(|e| anyhow::anyhow!("cannot read as users: {e}"))?;
    let public = match &settings.public_user {
        None => None,
        Some(name) => Some(
            access::Users::new(min_uid)
                .get(name)
                .map_err(|e| anyhow::anyhow!("public_user {name}: {e}"))?,
        ),
    };
    if public.is_none()
        && let Some(caller) = callers
            .names()
            .find(|n| callers.get(n).is_some_and(|c| !c.per_user))
    {
        anyhow::bail!(
            "caller {caller} names no users (per_user = false): as root, set [root] public_user \
             to the account its requests read as"
        );
    }
    Ok(RootMode {
        public,
        recheck: settings.recheck,
        granted: Default::default(),
    })
}

/// Run `f` reading as `reader` (root mode), or as the gateway.
fn read_as<T>(
    reader: &Option<Arc<access::Identity>>,
    f: impl FnOnce() -> T,
) -> Result<T, (StatusCode, String)> {
    match reader {
        None => Ok(f()),
        Some(id) => fsid::as_user(id, f).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("reading as {}: {e}", id.name),
            )
        }),
    }
}

/// Gives every request an audit note for its handler to fill, and in
/// service mode writes it once the response is known.
async fn audit_requests(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: axum::middleware::Next,
) -> Response {
    let note = audit::Note::default();
    request.extensions_mut().insert(note.clone());
    let peer = request
        .extensions()
        .get::<ConnectInfo<net::PeerAddr>>()
        .map(|c| c.0.0.ip());
    let response = next.run(request).await;
    if !state.callers.is_empty() {
        let reason = response
            .extensions()
            .get::<audit::ErrorMessage>()
            .map(|m| m.0.as_str());
        let status = response.status();
        if let Some(line) = note.line(links::now(), peer, status.as_u16(), reason) {
            state.audit.write(&line, !status.is_success());
        }
    }
    response
}

/// Routes of local mode, answered in service mode.
async fn not_in_service_mode() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "not available on this gateway (service mode): data is read through signed links, \
         /s/{link}/{profile}/{name}.zarr, which its callers create",
    )
}

async fn openapi() -> Response {
    static JSON: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let body = JSON.get_or_init(openapi_json).clone();
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// Portal: type a file's path, get its Zarr URLs and a list of its variables.
#[utoipa::path(
    get,
    path = "/",
    tag = "portal",
    params(
        ("token" = Option<String>, Query,
         description = "Access token as printed by `zarr-gateway serve`; `-` when started with `--no-token`"),
        ("path" = Option<String>, Query, description = "Absolute path of a file to open right away"),
    ),
    responses(
        (status = 200, description = "Portal page", content_type = "text/html", body = String),
        (status = 401, description = "Missing or wrong token"),
    )
)]
async fn portal_page(
    State(state): State<Arc<AppState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if !state.token_ok(query.get("token").map(String::as_str)) {
        return (
            StatusCode::UNAUTHORIZED,
            Html("<p>Missing or wrong token. Use the URL printed by <code>zarr-gateway serve</code>.</p>"),
        )
            .into_response();
    }
    let links = json!({
        "enabled": state.links.key.is_some(),
        "default": state.links.default_expiry.as_days(),
        "max": state.links.max_expiry.as_days(),
    });
    Html(portal::page(&state.roots, &state.public, &links)).into_response()
}

/// A Zarr v2 key of one file: metadata as JSON, chunks as bytes.
///
/// Supports `HEAD` and `If-None-Match`. The `ETag` changes when the file
/// changes (device, inode, size, mtime), and metadata is re-read then.
#[utoipa::path(
    get,
    path = "/z/{token}/{profile}/{path}",
    tag = "zarr",
    params(
        ("token" = String, Path,
         description = "Access token; `-` when the server runs with `--no-token` or for files \
under a public prefix"),
        ("profile" = String, Path, example = "python",
         description = "`python`: chunks are passed through untouched where Zarr can decode them \
(shuffle, big-endian kept). `browser`: little-endian and zlib only, for gridlook and zarr.js."),
        ("path" = String, Path, example = "work/bb1234/run1/tas.zarr/.zmetadata",
         description = "The file's absolute path without the leading slash, with its extension \
(`.nc`, `.grib2`, `.h5`, ...; `.json` or `.parq` for kerchunk references) replaced by `.zarr`, then \
optionally `/` and a Zarr v2 key: `.zmetadata`, `.zgroup`, `.zattrs`, `{array}/.zarray`, \
`{array}/.zattrs` or a chunk `{array}/{i}.{j}...`. Without a key, `.zmetadata` is returned. \
This parameter spans several path segments."),
    ),
    responses(
        (status = 200, description = "A metadata document (`application/json`) or a chunk \
(`application/octet-stream`, encoded as the array's `.zarray` says)",
         headers(
             ("ETag" = String, description = "Changes when the file changes"),
             ("Cache-Control" = String, description = "`private`, or `public` under a public \
prefix; 60 s for metadata, 600 s for chunks"),
         ),
         content(
             (serde_json::Value = "application/json"),
             (String = "application/octet-stream"),
         )),
        (status = 304, description = "Unchanged since the `If-None-Match` ETag"),
        (status = 401, description = "Missing or wrong token. Files under a public prefix need \
none; without the token, every other failure is reported as 401."),
        (status = 403, description = "The path is not under a served directory. Also returned \
when such a file does not exist, so files outside cannot be probed, and for a chunk of \
kerchunk references that point outside the served directories."),
        (status = 404, description = "No such file, profile or key, or no `.zarr` in the path. \
For a chunk: never written, which Zarr clients read as the fill value."),
        (status = 409, description = "`NAME.zarr` matches several files (e.g. `tas.nc` and \
`tas.grib2`); use the full file name, `tas.nc.zarr`"),
        (status = 422, description = "Not a netCDF, HDF5 or GRIB file nor kerchunk references, \
or it cannot be parsed"),
        (status = 500, description = "Reading or decoding the chunk failed"),
    )
)]
async fn zarr_path(
    State(state): State<Arc<AppState>>,
    UrlPath((token, profile, path)): UrlPath<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Ok(profile) = profile.parse::<Profile>() else {
        return error(
            StatusCode::NOT_FOUND,
            "profile must be 'python' or 'browser'",
        );
    };
    let authed = state.token_ok(Some(&token));
    let (file, key) = match state.resolve(&path) {
        Ok(found) => found,
        // Without the token, only public prefixes say why a path failed;
        // everything else is a plain 401, so nothing can be probed.
        Err((status, msg)) if authed || state.lexically_public(&path) => {
            return error(status, msg);
        }
        Err(_) => return unauthorized(),
    };
    let access = if state.is_public(&file) {
        Access::Public
    } else if authed {
        Access::Private
    } else {
        return unauthorized();
    };
    serve_key(state, profile, file, key, access, None, method, headers).await
}

/// A Zarr v2 key of a file, opened through a signed link.
///
/// Works like `/z/...` without a token. The link names the file; the last
/// path segment before the key is the file's store name (`tas.zarr`), for people
/// and clients that look for the suffix, and is not checked.
#[utoipa::path(
    get,
    path = "/s/{link}/{profile}/{path}",
    tag = "links",
    params(
        ("link" = String, Path, description = "Signed link as returned by `POST /api/links` \
or `zarr-gateway link`"),
        ("profile" = String, Path, example = "browser", description = "`python` or `browser`, as for `/z/`"),
        ("path" = String, Path, example = "tas.zarr/.zmetadata",
         description = "`{name}.zarr`, then optionally `/` and a Zarr v2 key"),
    ),
    responses(
        (status = 200, description = "Metadata (JSON) or chunk (bytes), as for `/z/`; \
`Cache-Control: public`, never beyond the link's expiry"),
        (status = 304, description = "Unchanged since the `If-None-Match` ETag"),
        (status = 403, description = "Invalid link, links disabled, or the file is no longer \
under a served directory"),
        (status = 404, description = "The file is gone, or no such key"),
        (status = 410, description = "The link has expired, or outlives the gateway's maximum expiry"),
    )
)]
async fn link_path(
    State(state): State<Arc<AppState>>,
    UrlPath((link, profile, rest)): UrlPath<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Ok(profile) = profile.parse::<Profile>() else {
        return error(
            StatusCode::NOT_FOUND,
            "profile must be 'python' or 'browser'",
        );
    };
    let claims = match state.link_key() {
        Ok(key) => match key.verify(&link) {
            Ok(claims) => claims,
            Err(_) => return error(StatusCode::FORBIDDEN, "invalid link"),
        },
        Err((status, msg)) => return error(status, msg),
    };
    let service = !state.callers.is_empty();
    // Service mode serves only links its callers made (v2), not ones made
    // in local mode with the same key.
    if service && claims.v != 2 {
        return error(StatusCode::FORBIDDEN, "invalid link");
    }
    if claims.expired(links::now()) {
        return error(StatusCode::GONE, "this link has expired");
    }
    if service {
        if let Err((status, msg)) = state.link_still_valid(&claims) {
            return error(status, msg);
        }
    } else if !claims.lifetime_within(state.links.max_expiry) {
        return error(
            StatusCode::GONE,
            "this link outlives the gateway's maximum expiry",
        );
    }

    let rest = rest.strip_suffix('/').unwrap_or(&rest);
    let (name, key) = rest.split_once('/').unwrap_or((rest, ""));
    if !name.ends_with(".zarr") {
        return error(
            StatusCode::NOT_FOUND,
            "expected /s/{link}/{profile}/{name}.zarr/{key}",
        );
    }
    let access = Access::Link {
        expires: claims.e,
        public_only: service && claims.e.is_none(),
    };
    // Root mode: read as the link's user, the kernel having said yes.
    let reader = if state.root.is_some() {
        let state2 = state.clone();
        let (user, linked) = (claims.u.clone(), claims.p.clone());
        match tokio::task::spawn_blocking(move || state2.link_reader(user.as_deref(), &linked))
            .await
        {
            Ok(Ok(reader)) => reader,
            Ok(Err((status, msg))) => return error(status, msg),
            Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    } else {
        None
    };
    if let Some(id) = claims.p.strip_prefix(aggregates::LINK_CLAIM) {
        let id = id.to_string();
        return serve_aggregate(
            &state,
            id,
            profile,
            key.to_string(),
            Some(access),
            reader,
            method,
            headers,
        )
        .await;
    }
    let file = match state.check_file(Path::new(&claims.p)) {
        Ok(file) => file,
        Err((status, msg)) => return error(status, format!("linked file: {msg}")),
    };
    if matches!(
        access,
        Access::Link {
            public_only: true,
            ..
        }
    ) && !state.is_public(&file)
    {
        return error(
            StatusCode::GONE,
            "this link outlives the data's public prefix",
        );
    }
    serve_key(
        state,
        profile,
        file,
        key.to_string(),
        access,
        reader,
        method,
        headers,
    )
    .await
}

#[derive(Deserialize, utoipa::ToSchema)]
struct LinkRequest {
    /// Absolute path of the file; or give `aggregate`.
    #[serde(default)]
    #[schema(example = "/work/bb1234/run1/tas.nc")]
    path: Option<String>,
    /// Id of a built aggregate or computed dataset, as returned by
    /// `POST /api/aggregates` or `POST /api/computed`.
    #[serde(default)]
    aggregate: Option<String>,
    /// Days the link stays valid; `-1` for never. Default: the gateway's
    /// `links.default_expiry`.
    #[serde(default)]
    #[schema(example = 7.0)]
    expires: Option<f64>,
    /// Service mode: the user the link is for. Required from callers that
    /// work for users, refused from others and in local mode.
    #[serde(default)]
    #[schema(example = "k204230")]
    user: Option<String>,
    /// Service mode: a shared link, meant to be passed on, with the
    /// caller's lifetimes for shared links (if it may make them at all).
    #[serde(default)]
    shared: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
struct LinkResponse {
    /// The signed link.
    link: String,
    /// URL path for gridlook and zarr.js.
    browser: String,
    /// URL path for xarray and zarr-python.
    python: String,
    /// When the link expires, seconds since the Unix epoch; absent if never.
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
}

/// Create a signed link that opens one file, or one aggregate, for anyone
/// until it expires.
///
/// Needs the token, and `links.allow_public` in the gateway's config.
#[utoipa::path(
    post,
    path = "/api/links",
    security((), ("caller" = [])),
    tag = "links",
    params(("token" = String, Query, description = "Local mode: the access token (`-` with `--no-token`); service mode: leave out and send `Authorization: Bearer`")),
    request_body = LinkRequest,
    responses(
        (status = 200, description = "The link; URL paths are relative to the gateway", body = LinkResponse),
        (status = 400, description = "Bad expiry, or longer than `links.max_expiry`"),
        (status = 401, description = "Missing or wrong token"),
        (status = 403, description = "Links are disabled, or the path is not under a served directory"),
        (status = 404, description = "No such file or aggregate"),
        (status = 409, description = "The aggregate is still building"),
        (status = 422, description = "Not a netCDF, HDF5 or GRIB file nor kerchunk references, \
or it cannot be parsed"),
    )
)]
async fn create_link(
    State(state): State<Arc<AppState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    Extension(note): Extension<audit::Note>,
    axum::Json(request): axum::Json<LinkRequest>,
) -> Response {
    note.event("link");
    note.user(request.user.as_deref());
    if let Some(path) = &request.path {
        note.path(path);
    }
    if let Some(id) = &request.aggregate {
        note.aggregate(id);
    }
    let who = match state.authorize(&headers, &query) {
        Ok(who) => who,
        Err(response) => return *response,
    };
    who.note(&note);
    let user = match who.user(request.user.as_deref()) {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let key = match state.link_key() {
        Ok(key) => key,
        Err((status, msg)) => return error(status, msg),
    };
    let expiry = match state.link_expiry(&who, request.expires, request.shared) {
        Ok(expiry) => expiry,
        Err(response) => return *response,
    };
    if request.shared {
        note.shared();
    }
    let shared = request.shared;
    if let Some(id) = request.aggregate.as_deref() {
        if request.path.is_some() {
            return error(StatusCode::BAD_REQUEST, "give path or aggregate, not both");
        }
        let link = NewLink {
            expiry,
            who: &who,
            user: user.as_deref(),
            shared,
        };
        return link_aggregate(&state, key, id, link, &note).await;
    }
    let Some(path) = request.path.clone() else {
        return error(StatusCode::BAD_REQUEST, "give path or aggregate");
    };
    let state2 = state.clone();
    let user2 = user.clone();
    let checked = tokio::task::spawn_blocking(move || {
        let mut checker = state2.checker(user2.as_deref())?;
        let file = state2.check_file_for(Path::new(&path), checker.as_mut())?;
        Ok::<_, (StatusCode, String)>((file, checker.and_then(|c| c.reader())))
    })
    .await;
    let (file, reader) = match checked {
        Ok(Ok(found)) => found,
        Ok(Err((status, msg))) => return error(status, msg),
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    // Only link files the gateway can actually serve.
    let state2 = state.clone();
    let file2 = file.clone();
    let opened = tokio::task::spawn_blocking(move || {
        read_as(&reader, || state2.cache.get(&file2).map(|_| ()))
    })
    .await;
    match opened {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => {
            return error(
                dataset_status(&e, StatusCode::UNPROCESSABLE_ENTITY),
                e.to_string(),
            );
        }
        Ok(Err((status, msg))) => return error(status, msg),
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
    if expiry == Expiry::Never && !state.callers.is_empty() && !state.is_public(&file) {
        return never_only_public();
    }
    let claims = who.claims(
        Claims::new(&file, links::now(), expiry),
        user.as_deref(),
        shared,
    );
    note.path(&file.display().to_string());
    note.expires_at(claims.e);
    let link = key.sign(&claims);
    let (browser, python) = link_urls(&link, &file);
    axum::Json(LinkResponse {
        link,
        browser,
        python,
        expires_at: claims.e,
    })
    .into_response()
}

/// What a new link is to be.
struct NewLink<'a> {
    expiry: Expiry,
    who: &'a Who,
    user: Option<&'a str>,
    shared: bool,
}

/// A signed link to a built aggregate. The aggregate is kept at least as
/// long as the link lives.
async fn link_aggregate(
    state: &Arc<AppState>,
    key: &LinkKey,
    id: &str,
    link: NewLink<'_>,
    note: &audit::Note,
) -> Response {
    let NewLink {
        expiry,
        who,
        user,
        shared,
    } = link;
    let Some(aggregates) = state.aggregates.clone() else {
        return aggregates_off();
    };
    if !aggregates::is_id(id) {
        return error(StatusCode::NOT_FOUND, "no such aggregate");
    }
    let claims = who.claims(
        Claims::new(
            Path::new(&format!("{}{id}", aggregates::LINK_CLAIM)),
            links::now(),
            expiry,
        ),
        user,
        shared,
    );
    let never_needs_public = expiry == Expiry::Never && !state.callers.is_empty();
    let until = claims
        .e
        .map(|e| std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(e));
    let id = id.to_string();
    let id2 = id.clone();
    let state2 = state.clone();
    let user = user.map(str::to_string);
    // Ids are shared by everyone who asks for the same files, so the
    // user's access to the inputs is checked here too, not only when the
    // aggregate was built (perhaps for someone else).
    let status = tokio::task::spawn_blocking(move || -> Result<(), Box<Response>> {
        let status = aggregates
            .status(&id2)
            .map_err(|e| Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())))?;
        match status {
            Status::Ready(opened) => {
                if never_needs_public && !opened.public {
                    return Err(Box::new(never_only_public()));
                }
                let mut checker = state2
                    .checker(user.as_deref())
                    .map_err(|(status, msg)| Box::new(error(status, msg)))?;
                state2
                    .check_inputs(
                        checker.as_mut(),
                        opened.aggregate.files.iter().map(|f| f.path.as_path()),
                    )
                    .map_err(|r| Box::new(reject(r)))?;
                aggregates.keep_until(&id2, until);
                Ok(())
            }
            Status::Building { .. } => Err(Box::new(error(
                StatusCode::CONFLICT,
                "the aggregate is still building",
            ))),
            _ => Err(Box::new(error(StatusCode::NOT_FOUND, "no such aggregate"))),
        }
    })
    .await;
    match status {
        Ok(Ok(())) => {}
        Ok(Err(response)) => return *response,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
    note.expires_at(claims.e);
    let link = key.sign(&claims);
    axum::Json(LinkResponse {
        browser: format!("/s/{link}/browser/{id}.zarr"),
        python: format!("/s/{link}/python/{id}.zarr"),
        link,
        expires_at: claims.e,
    })
    .into_response()
}

fn never_only_public() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "links that never expire are only made for data under a public prefix",
    )
}

fn aggregates_off() -> Response {
    error(
        StatusCode::NOT_IMPLEMENTED,
        "aggregates are off on this gateway: set `dir` in the [aggregates] section of its config",
    )
}

/// Files to join into one store.
#[derive(Deserialize, utoipa::ToSchema)]
struct AggregateRequest {
    /// Absolute paths of files.
    #[serde(default)]
    #[schema(example = json!(["/work/bb1234/run1/tas_2020.nc", "/work/bb1234/run1/tas_2021.nc"]))]
    files: Vec<String>,
    /// Absolute patterns, as in a shell: `*`, `?` and `[...]` match within
    /// one directory level (`**` is refused) and never names starting with
    /// a dot; `{a,b}` expands to one pattern per alternative. Matching
    /// starts in a served directory. A pattern starting with `!` excludes
    /// what it matches from all files and other patterns, in any order;
    /// one that excludes nothing is refused, like one that matches nothing.
    #[serde(default)]
    #[schema(example = json!(["/work/bb1234/run1/{tas,pr}/*_202[0-4]*.nc", "!/work/bb1234/run1/pr/*_2022*.nc"]))]
    patterns: Vec<String>,
    /// The dimension to join along.
    #[serde(default = "default_concat_dim")]
    #[schema(example = "time")]
    concat_dim: String,
    /// Service mode: the user the request is for (see `POST /api/links`).
    #[serde(default)]
    #[schema(example = "k204230")]
    user: Option<String>,
}

fn default_concat_dim() -> String {
    "time".to_string()
}

/// Files and patterns to look at before joining them.
#[derive(Deserialize, utoipa::ToSchema)]
struct PreviewRequest {
    /// As for `POST /api/aggregates`.
    #[serde(default)]
    files: Vec<String>,
    /// As for `POST /api/aggregates`, `!` exclusions included.
    #[serde(default)]
    #[schema(example = json!(["/work/bb1234/day/*/v1/*.nc", "!/work/bb1234/day/clh/v1/*.nc"]))]
    patterns: Vec<String>,
}

/// What a request's entries would join.
#[derive(Debug, Serialize, utoipa::ToSchema)]
struct Preview {
    /// Files a join would read: all found, less those excluded.
    files: usize,
    /// The most this gateway joins (`aggregates.max_files`).
    max_files: usize,
    /// One per file, pattern and exclusion, in that order.
    entries: Vec<EntryPreview>,
}

/// What a file, pattern or exclusion is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
enum EntryKind {
    File,
    Pattern,
    Exclusion,
}

/// What one entry matches.
#[derive(Debug, Serialize, utoipa::ToSchema)]
struct EntryPreview {
    /// As given.
    entry: String,
    kind: EntryKind,
    /// Files it matches; for an exclusion, the files it removes.
    files: usize,
    /// Of a file's or pattern's files, those exclusions remove.
    excluded: usize,
    /// Why it would be refused, if it would.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    problems: Vec<FileProblem>,
    /// For a pattern: its files by the name its first wildcard (or brace)
    /// component matched, e.g. the variable in `.../day/*/v1/*.nc`; left
    /// out when there are more than 1000 names, or when each name has one
    /// file (a `*` in the file name).
    #[serde(skip_serializing_if = "Option::is_none")]
    groups: Option<Vec<Group>>,
    /// How many names there are, when more than 1000.
    #[serde(skip_serializing_if = "Option::is_none")]
    names: Option<usize>,
}

/// A pattern's files with one name at its first wildcard.
#[derive(Debug, Serialize, utoipa::ToSchema)]
struct Group {
    #[schema(example = "clh")]
    name: String,
    files: usize,
    /// Of these, removed by exclusions.
    excluded: usize,
    /// The exclusions that remove them, as given.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    excluded_by: Vec<String>,
}

/// Why a file or pattern was refused or cannot be joined.
#[derive(Debug, Serialize, utoipa::ToSchema)]
struct FileProblem {
    /// The file or pattern; absent for problems of no single file.
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    reason: String,
}

/// Where an aggregate stands.
#[derive(Serialize, utoipa::ToSchema)]
struct AggregateStatus {
    /// The same files and options always give the same id.
    #[schema(example = "3f2a9c0d41b87e65a1c0e9f4d2b7a815")]
    id: String,
    /// `building`, `ready` or `failed`.
    status: String,
    /// The store's name in `/a/{token}/{profile}/{store}`. Or make a signed
    /// link: `POST /api/links` with `aggregate`.
    #[schema(example = "3f2a9c0d41b87e65a1c0e9f4d2b7a815.zarr")]
    store: String,
    /// Where to ask how it is going (add `?token=`).
    status_url: String,
    /// Number of files.
    files: usize,
    /// While building: files read so far.
    #[serde(skip_serializing_if = "Option::is_none")]
    files_read: Option<usize>,
    /// When ready: the size of each dimension.
    #[serde(skip_serializing_if = "Option::is_none")]
    dims: Option<std::collections::BTreeMap<String, u64>>,
    /// When ready: the arrays that are not coordinates.
    #[serde(skip_serializing_if = "Option::is_none")]
    variables: Option<Vec<String>>,
    /// When ready: attributes dropped because files differ, and the like.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// When failed: why the files cannot be joined, each problem with its
    /// file (the first 1000).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    errors: Vec<FileProblem>,
    /// Problems found beyond those in `errors`.
    #[serde(skip_serializing_if = "is_zero")]
    more_errors: usize,
    /// When ready: what it offers for `POST /api/computed`, as
    /// `GET /api/computed/offer` answers.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    compute: Option<Value>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl AggregateStatus {
    fn new(id: &str, status: &Status) -> Option<Self> {
        let mut s = AggregateStatus {
            id: id.to_string(),
            status: String::new(),
            store: format!("{id}.zarr"),
            status_url: format!("/api/aggregates/{id}"),
            files: 0,
            files_read: None,
            dims: None,
            variables: None,
            warnings: Vec::new(),
            errors: Vec::new(),
            more_errors: 0,
            compute: None,
        };
        match status {
            Status::Building { read, total, .. } => {
                s.status = "building".into();
                s.files = *total;
                s.files_read = Some(*read);
            }
            Status::Failed {
                problems, total, ..
            } => {
                s.status = "failed".into();
                s.files = *total;
                s.more_errors = problems.more;
                s.errors = problems
                    .list
                    .iter()
                    .map(|p| FileProblem {
                        file: p.file.as_ref().map(|f| f.display().to_string()),
                        reason: p.reason.clone(),
                    })
                    .collect();
            }
            Status::Ready(opened) => {
                let (dims, variables) = opened.summary();
                s.status = "ready".into();
                s.files = opened.aggregate.files.len();
                s.dims = Some(dims);
                s.variables = Some(variables);
                s.warnings = opened.aggregate.warnings.clone();
                s.compute = serde_json::to_value(compute::offer(&opened.loaded.dataset)).ok();
            }
            Status::Unknown => return None,
        }
        Some(s)
    }
}

/// A refusal: status, message and the files it concerns.
type Rejection = (StatusCode, String, Vec<FileProblem>);

fn reject((status, message, mut errors): Rejection) -> Response {
    let most = zarr_gateway_formats::aggregate::MAX_PROBLEMS;
    let more = errors.len().saturating_sub(most);
    errors.truncate(most);
    let mut body = json!({"error": message, "errors": errors});
    if more > 0 {
        body["more_errors"] = json!(more);
    }
    let mut response = (status, axum::Json(body)).into_response();
    response
        .extensions_mut()
        .insert(audit::ErrorMessage(message));
    response
}

/// What one entry of a request found: a file, a pattern or an exclusion.
struct Entry {
    /// As given.
    text: String,
    kind: EntryKind,
    /// The files it matched (canonical; for an exclusion, those it removes),
    /// with, for a pattern, the name its first wildcard component matched.
    matched: Vec<(PathBuf, Option<String>)>,
    /// What is wrong with it: status, what it concerns, why.
    problems: Vec<(StatusCode, String, String)>,
}

/// What a request's entries found, before anything is refused.
struct Collected {
    entries: Vec<Entry>,
    /// Every file the files and patterns found, with the paths it was
    /// found under.
    found: std::collections::BTreeMap<PathBuf, Vec<PathBuf>>,
    /// The files exclusions remove, with the entries (indexes) that do.
    dropped: std::collections::BTreeMap<PathBuf, Vec<usize>>,
}

/// The index of the first path component of `pattern` with a wildcard or
/// braces, as `Path::components` counts (the root is 0).
fn first_wildcard(pattern: &str) -> Option<usize> {
    Path::new(pattern).components().position(|c| {
        c.as_os_str()
            .to_string_lossy()
            .contains(['*', '?', '[', '{'])
    })
}

impl AppState {
    /// Find what each entry of a request matches. Braces expand to several
    /// patterns; an entry starting with `!` removes the files it matches
    /// from all the others, whatever the order. Only a walk past
    /// `most_walked` files stops early; every other problem is noted on
    /// its entry.
    fn collect(
        &self,
        files: &[String],
        patterns: &[String],
        most_walked: usize,
    ) -> Result<Collected, Rejection> {
        let mut entries: Vec<Entry> = Vec::new();
        let mut found: std::collections::BTreeMap<PathBuf, Vec<PathBuf>> = Default::default();
        let new = |text: &str, kind| Entry {
            text: text.to_string(),
            kind,
            matched: Vec::new(),
            problems: Vec::new(),
        };
        let bad = StatusCode::BAD_REQUEST;
        let nothing = |pattern: &str, what: &str| {
            if patterns::looks_like_regex(pattern) {
                format!("{what}; {}", patterns::SYNTAX)
            } else {
                what.to_string()
            }
        };
        let well_formed = |pattern: &str| {
            let path = Path::new(pattern);
            path.is_absolute()
                && !pattern.contains("**")
                && !path
                    .components()
                    .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        };
        let malformed = "patterns must be absolute, without `..` or `**`".to_string();
        let options = glob::MatchOptions {
            case_sensitive: true,
            require_literal_separator: true,
            require_literal_leading_dot: true,
        };
        let magic = |c: &Component| c.as_os_str().to_string_lossy().contains(['*', '?', '[']);
        let excluded = |s: &&String| s.starts_with('!');

        for file in files.iter().filter(|f| !excluded(f)) {
            let mut entry = new(file, EntryKind::File);
            match self.check_file(Path::new(file)) {
                Ok(full) => {
                    found
                        .entry(full.clone())
                        .or_default()
                        .push(PathBuf::from(file));
                    entry.matched.push((full, None));
                }
                Err((status, msg)) => {
                    let status = if status == StatusCode::FORBIDDEN {
                        status
                    } else {
                        bad
                    };
                    entry.problems.push((status, file.clone(), msg));
                }
            }
            entries.push(entry);
        }

        for pattern in patterns.iter().filter(|p| !excluded(p)) {
            let mut entry = new(pattern, EntryKind::Pattern);
            let level = first_wildcard(pattern);
            let alternatives = match patterns::expand_braces(pattern) {
                Ok(alternatives) => alternatives,
                Err(e) => {
                    entry
                        .problems
                        .push((bad, pattern.clone(), format!("bad pattern: {e}")));
                    entries.push(entry);
                    continue;
                }
            };
            for alternative in &alternatives {
                // Problems name the alternative, so it is clear which one.
                let path = Path::new(alternative);
                if !well_formed(alternative) {
                    entry
                        .problems
                        .push((bad, alternative.clone(), malformed.clone()));
                    continue;
                }
                // Matching reads the directories from the first wildcard on,
                // so the part before it must be served.
                let fixed: PathBuf = path.components().take_while(|c| !magic(c)).collect();
                let served = |p: &Path| self.roots.iter().any(|r| p.starts_with(&r.canonical));
                if !self.lexically_inside(&fixed)
                    || fixed.canonicalize().is_ok_and(|full| !served(&full))
                {
                    let why = "path is not under a served directory".to_string();
                    entry
                        .problems
                        .push((StatusCode::FORBIDDEN, alternative.clone(), why));
                    continue;
                }
                let walk = match glob::glob_with(alternative, options) {
                    Ok(walk) => walk,
                    Err(e) => {
                        let why = format!("bad pattern: {}", e.msg);
                        entry.problems.push((bad, alternative.clone(), why));
                        continue;
                    }
                };
                let mut matched = 0usize;
                for hit in walk.flatten() {
                    let Ok(full) = self.check_file(&hit) else {
                        continue;
                    };
                    matched += 1;
                    let name = level
                        .and_then(|l| hit.components().nth(l))
                        .map(|c| c.as_os_str().to_string_lossy().into_owned());
                    found.entry(full.clone()).or_default().push(hit);
                    entry.matched.push((full, name));
                    if found.len() > most_walked {
                        return Err((
                            StatusCode::PAYLOAD_TOO_LARGE,
                            format!(
                                "the patterns match more than {most_walked} files before \
                                 exclusions (10 times aggregates.max_files)"
                            ),
                            Vec::new(),
                        ));
                    }
                }
                if matched == 0 {
                    let why = nothing(pattern, "no data files match");
                    entry.problems.push((bad, alternative.clone(), why));
                }
            }
            entries.push(entry);
        }

        // Exclusions take away from everything found, each judged against
        // all of it, so their order does not matter.
        let mut dropped: std::collections::BTreeMap<PathBuf, Vec<usize>> = Default::default();
        for exclude in files.iter().chain(patterns).filter(excluded) {
            let index = entries.len();
            let mut entry = new(exclude, EntryKind::Exclusion);
            let body = &exclude[1..];
            let alternatives = match patterns::expand_braces(body) {
                Ok(alternatives) => alternatives,
                Err(e) => {
                    entry
                        .problems
                        .push((bad, exclude.clone(), format!("bad pattern: {e}")));
                    entries.push(entry);
                    continue;
                }
            };
            for alternative in alternatives {
                let shown = format!("!{alternative}");
                if !well_formed(&alternative) {
                    entry.problems.push((bad, shown, malformed.clone()));
                    continue;
                }
                // As written, and with its fixed start resolved, so that an
                // exclusion through a symlink still finds the real files.
                let mut forms = vec![alternative.clone()];
                let path = Path::new(&alternative);
                let fixed: PathBuf = path.components().take_while(|c| !magic(c)).collect();
                if let Ok(real) = fixed.canonicalize()
                    && real != fixed
                {
                    let real = glob::Pattern::escape(&real.to_string_lossy());
                    let rest: PathBuf =
                        path.components().skip(fixed.components().count()).collect();
                    forms.push(if rest.as_os_str().is_empty() {
                        real
                    } else {
                        Path::new(&real).join(rest).to_string_lossy().into_owned()
                    });
                }
                let compiled: Result<Vec<glob::Pattern>, _> =
                    forms.iter().map(|f| glob::Pattern::new(f)).collect();
                let compiled = match compiled {
                    Ok(compiled) => compiled,
                    Err(e) => {
                        entry
                            .problems
                            .push((bad, shown, format!("bad pattern: {}", e.msg)));
                        continue;
                    }
                };
                let mut any = false;
                for (full, spellings) in &found {
                    let hit = compiled.iter().any(|p| {
                        p.matches_path_with(full, options)
                            || spellings.iter().any(|s| p.matches_path_with(s, options))
                    });
                    if hit {
                        any = true;
                        let by = dropped.entry(full.clone()).or_default();
                        if !by.contains(&index) {
                            by.push(index);
                            entry.matched.push((full.clone(), None));
                        }
                    }
                }
                if !any {
                    entry
                        .problems
                        .push((bad, shown, nothing(body, "excludes no file")));
                }
            }
            entries.push(entry);
        }
        Ok(Collected {
            entries,
            found,
            dropped,
        })
    }

    /// The files a request names, sorted and canonical, or why it is
    /// refused. Files must be data files under the served directories;
    /// patterns are matched from a served directory, and what they match
    /// outside one is skipped.
    fn expand(
        &self,
        files: &[String],
        patterns: &[String],
        max: usize,
    ) -> Result<Vec<PathBuf>, Rejection> {
        let collected = self.collect(files, patterns, max.saturating_mul(10))?;
        let (mut forbidden, mut missing) = (Vec::new(), Vec::new());
        for entry in &collected.entries {
            for (status, what, why) in &entry.problems {
                let problem = FileProblem {
                    file: Some(what.clone()),
                    reason: why.clone(),
                };
                if *status == StatusCode::FORBIDDEN {
                    forbidden.push(problem);
                } else {
                    missing.push(problem);
                }
            }
        }
        if !forbidden.is_empty() {
            return Err((
                StatusCode::FORBIDDEN,
                "not under a served directory".into(),
                forbidden,
            ));
        }
        if !missing.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                "missing files, or patterns that match nothing".into(),
                missing,
            ));
        }
        let dropped = &collected.dropped;
        let left: Vec<PathBuf> = collected
            .found
            .into_keys()
            .filter(|f| !dropped.contains_key(f))
            .collect();
        if left.is_empty() && !dropped.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                "the exclusions (`!`) leave no file".into(),
                Vec::new(),
            ));
        }
        if left.len() > max {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "more than {max} files, the most this gateway joins (aggregates.max_files)"
                ),
                Vec::new(),
            ));
        }
        if left.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                "give files or patterns".into(),
                Vec::new(),
            ));
        }
        Ok(left)
    }

    /// What a request's entries match, without joining anything: per entry
    /// its count and problems, and for a pattern its files by the name its
    /// first wildcard matched.
    fn preview(
        &self,
        files: &[String],
        patterns: &[String],
        max: usize,
    ) -> Result<Preview, Rejection> {
        let collected = self.collect(files, patterns, max.saturating_mul(10))?;
        let dropped = &collected.dropped;
        let entries = collected
            .entries
            .iter()
            .map(|entry| {
                let excluded = match entry.kind {
                    EntryKind::Exclusion => entry.matched.len(),
                    _ => entry
                        .matched
                        .iter()
                        .filter(|(f, _)| dropped.contains_key(f))
                        .count(),
                };
                let mut groups: std::collections::BTreeMap<&str, Group> = Default::default();
                if entry.kind == EntryKind::Pattern {
                    for (full, name) in &entry.matched {
                        let Some(name) = name else { continue };
                        let group = groups.entry(name).or_insert_with(|| Group {
                            name: name.clone(),
                            files: 0,
                            excluded: 0,
                            excluded_by: Vec::new(),
                        });
                        group.files += 1;
                        if let Some(by) = dropped.get(full) {
                            group.excluded += 1;
                            for &i in by {
                                let text = &collected.entries[i].text;
                                if !group.excluded_by.contains(text) {
                                    group.excluded_by.push(text.clone());
                                }
                            }
                        }
                    }
                }
                // Names that group nothing (one file each, as with a `*` in
                // the file name) are not worth listing.
                let names = groups.len();
                let grouping = names < entry.matched.iter().filter(|(_, n)| n.is_some()).count();
                EntryPreview {
                    entry: entry.text.clone(),
                    kind: entry.kind,
                    files: entry.matched.len(),
                    excluded,
                    problems: entry
                        .problems
                        .iter()
                        .map(|(_, what, why)| FileProblem {
                            file: Some(what.clone()),
                            reason: why.clone(),
                        })
                        .collect(),
                    groups: (grouping && names <= MOST_GROUPS)
                        .then(|| groups.into_values().collect()),
                    names: (grouping && names > MOST_GROUPS).then_some(names),
                }
            })
            .collect();
        let files = collected
            .found
            .keys()
            .filter(|f| !dropped.contains_key(*f))
            .count();
        Ok(Preview {
            files,
            max_files: max,
            entries,
        })
    }
}

/// Most names a preview lists per pattern.
const MOST_GROUPS: usize = 1000;

/// Join files into one store.
///
/// Expands the patterns and checks that the files exist, then answers at
/// once while the files are read and checked in the background. Poll the
/// status until it is `ready`, or `failed` with every problem. Asking again
/// for the same files gives the same id: the stored aggregate if no file
/// changed since, otherwise a new build.
#[utoipa::path(
    post,
    path = "/api/aggregates",
    security((), ("caller" = [])),
    tag = "aggregates",
    params(("token" = String, Query, description = "Local mode: the access token (`-` with `--no-token`); service mode: leave out and send `Authorization: Bearer`")),
    request_body = AggregateRequest,
    responses(
        (status = 201, description = "A build started; `Location` is the status URL", body = AggregateStatus),
        (status = 200, description = "Already built from these unchanged files, or being built", body = AggregateStatus),
        (status = 400, description = "Missing files, patterns that match nothing or a bad pattern; \
`errors` lists each"),
        (status = 401, description = "Missing or wrong token"),
        (status = 403, description = "Files or patterns outside the served directories; `errors` lists each"),
        (status = 413, description = "More files than `aggregates.max_files`"),
        (status = 501, description = "Aggregates are off: no `[aggregates]` directory in the config"),
    )
)]
async fn create_aggregate(
    State(state): State<Arc<AppState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    Extension(note): Extension<audit::Note>,
    axum::Json(request): axum::Json<AggregateRequest>,
) -> Response {
    note.event("aggregate");
    note.user(request.user.as_deref());
    let who = match state.authorize(&headers, &query) {
        Ok(who) => who,
        Err(response) => return *response,
    };
    who.note(&note);
    let user = match who.user(request.user.as_deref()) {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let Some(aggregates) = state.aggregates.clone() else {
        return aggregates_off();
    };
    // Matching a pattern lists directories as the gateway's account, which
    // would tell the user names of files they may not see.
    if user.is_some() && request.patterns.iter().any(|p| !p.is_empty()) {
        return error(
            StatusCode::BAD_REQUEST,
            "patterns are not taken with a user: send the files (`files`, `!` exclusions allowed)",
        );
    }
    if request.concat_dim.is_empty() || request.concat_dim.contains('/') {
        return error(
            StatusCode::BAD_REQUEST,
            "concat_dim must be a dimension name",
        );
    }
    let runtime = tokio::runtime::Handle::current();
    let state2 = state.clone();
    let note2 = note.clone();
    let result =
        tokio::task::spawn_blocking(move || -> Result<(String, bool, Status), Box<Response>> {
            let max = aggregates.settings.max_files;
            let mut checker = state2
                .checker(user.as_deref())
                .map_err(|(status, msg)| Box::new(error(status, msg)))?;
            // As root, finding the files happens as the user (or the
            // public user) too.
            let expand = || state2.expand(&request.files, &request.patterns, max);
            let expanded = match &checker {
                Some(c) => c.run(expand).map_err(|e| {
                    Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
                })?,
                None => expand(),
            };
            let files = expanded.map_err(|r| Box::new(reject(r)))?;
            note2.files(&files);
            state2
                .check_inputs(checker.as_mut(), files.iter().map(PathBuf::as_path))
                .map_err(|r| Box::new(reject(r)))?;
            let internal = |e: zarr_gateway_core::Error| {
                Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
            };
            let reader = checker.and_then(|c| c.reader());
            let (id, started) = aggregates
                .request(files, request.concat_dim, &runtime, reader)
                .map_err(internal)?;
            let status = aggregates.status(&id).map_err(internal)?;
            Ok((id, started, status))
        })
        .await;
    let (id, started, status) = match result {
        Ok(Ok(found)) => found,
        Ok(Err(response)) => return *response,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    note.id(&id);
    let Some(body) = AggregateStatus::new(&id, &status) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "the aggregate vanished");
    };
    let code = if started {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let mut response = (code, axum::Json(body)).into_response();
    if let Ok(location) = HeaderValue::from_str(&format!("/api/aggregates/{id}")) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

/// See what files and patterns match, before joining them.
///
/// Expands the patterns and exclusions as `POST /api/aggregates` would, and
/// answers with what each matches instead of refusing: counts, problems,
/// and for each pattern its files by the name its first wildcard matched
/// (in `.../day/*/v1/*.nc`, the variables), with how many of them
/// exclusions remove and which. Reads directories only, no file.
#[utoipa::path(
    post,
    path = "/api/patterns",
    tag = "aggregates",
    params(("token" = String, Query, description = "Local mode: the access token (`-` with `--no-token`); service mode: leave out and send `Authorization: Bearer`")),
    request_body = PreviewRequest,
    responses(
        (status = 200, description = "What each entry matches", body = Preview),
        (status = 401, description = "Missing or wrong token"),
        (status = 413, description = "The patterns match more than 10 times `aggregates.max_files`"),
        (status = 501, description = "Aggregates are off"),
    )
)]
async fn preview_patterns(
    State(state): State<Arc<AppState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    axum::Json(request): axum::Json<PreviewRequest>,
) -> Response {
    let _who = match state.authorize(&headers, &query) {
        Ok(who) => who,
        Err(response) => return *response,
    };
    let Some(aggregates) = state.aggregates.clone() else {
        return aggregates_off();
    };
    let max = aggregates.settings.max_files;
    let result =
        tokio::task::spawn_blocking(move || state.preview(&request.files, &request.patterns, max))
            .await;
    match result {
        Ok(Ok(preview)) => axum::Json(preview).into_response(),
        Ok(Err(rejection)) => reject(rejection),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// How joining files is going.
#[utoipa::path(
    get,
    path = "/api/aggregates/{id}",
    security((), ("caller" = [])),
    tag = "aggregates",
    params(
        ("id" = String, Path, description = "As returned by `POST /api/aggregates`"),
        ("token" = String, Query, description = "Local mode: the access token (`-` with `--no-token`); service mode: leave out and send `Authorization: Bearer`"),
    ),
    responses(
        (status = 200, description = "`building` with `files_read`, `ready` with dimensions and \
variables, or `failed` with every problem", body = AggregateStatus),
        (status = 401, description = "Missing or wrong token"),
        (status = 404, description = "No such aggregate: never asked for, deleted after going \
unused, or failed before the gateway restarted. Ask for it again."),
        (status = 501, description = "Aggregates are off"),
    )
)]
async fn aggregate_status(
    State(state): State<Arc<AppState>>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    Extension(note): Extension<audit::Note>,
) -> Response {
    note.refusals("aggregate-status");
    note.aggregate(&id);
    let who = match state.authorize(&headers, &query) {
        Ok(who) => who,
        Err(response) => return *response,
    };
    who.note(&note);
    let Some(aggregates) = state.aggregates.clone() else {
        return aggregates_off();
    };
    if !aggregates::is_id(&id) {
        return error(StatusCode::NOT_FOUND, "no such aggregate");
    }
    let result = tokio::task::spawn_blocking(move || {
        aggregates
            .status(&id)
            .map(|status| AggregateStatus::new(&id, &status))
    })
    .await;
    match result {
        Ok(Ok(Some(body))) => axum::Json(body).into_response(),
        Ok(Ok(None)) => error(StatusCode::NOT_FOUND, "no such aggregate; ask for it again"),
        Ok(Err(e)) => error(
            dataset_status(&e, StatusCode::INTERNAL_SERVER_ERROR),
            e.to_string(),
        ),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Means over time or area to compute.
#[derive(Deserialize, utoipa::ToSchema)]
struct ComputedRequest {
    /// Id of a built aggregate (or computed dataset); or give `path`.
    #[serde(default)]
    aggregate: Option<String>,
    /// Absolute path of a file; or give `aggregate`.
    #[serde(default)]
    #[schema(example = "/work/bb1234/run1/tas.nc")]
    path: Option<String>,
    /// The variables to compute.
    #[schema(example = json!(["tas", "pr"]))]
    variables: Vec<String>,
    /// A mean over time per `all` (the whole range), `year`, `season`
    /// (DJF, MAM, JJA, SON), `month` or `day`; left out: none.
    #[serde(default)]
    #[schema(example = "month")]
    time: Option<String>,
    /// With `time` `month` or `season`: all years together (12 or 4 steps).
    #[serde(default)]
    climatology: bool,
    /// A mean over the horizontal, weighted by cell area.
    #[serde(default)]
    area: bool,
    /// First and last period to use: `1991`, `1991-06` or `1991-06-15`
    /// (whole years, months or days); `null` leaves that end open.
    #[serde(default)]
    #[schema(example = json!(["1991", "2020"]))]
    range: Option<Vec<Option<String>>>,
    /// Only `mean` for now.
    #[serde(default)]
    stat: Option<String>,
    /// Service mode: the user the request is for (see `POST /api/links`).
    #[serde(default)]
    #[schema(example = "k204230")]
    user: Option<String>,
}

/// Where a computation stands.
#[derive(Serialize, utoipa::ToSchema)]
struct ComputedStatus {
    #[schema(example = "8b1f0e6a3c2d4e5f6a7b8c9d0e1f2a3b")]
    id: String,
    /// `computing`, `ready` or `failed`.
    status: String,
    /// The store's name in `/a/{token}/{profile}/{store}`. Or make a signed
    /// link: `POST /api/links` with `aggregate` set to the id.
    store: String,
    /// Where to ask how it is going (add `?token=`).
    status_url: String,
    /// What is computed, in words.
    #[schema(example = "mean over time per month, 1991-01-01 to 2020-12-31")]
    description: String,
    /// While computing: time steps to read, in all variables.
    #[serde(skip_serializing_if = "Option::is_none")]
    steps: Option<usize>,
    /// While computing: time steps read so far.
    #[serde(skip_serializing_if = "Option::is_none")]
    steps_read: Option<usize>,
    /// When ready: the size of each dimension.
    #[serde(skip_serializing_if = "Option::is_none")]
    dims: Option<std::collections::BTreeMap<String, u64>>,
    /// When ready: the variables computed.
    #[serde(skip_serializing_if = "Option::is_none")]
    variables: Option<Vec<String>>,
    /// When ready: the dates of the result's time steps (its time values
    /// in its calendar), if it has a time axis.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dates: Vec<String>,
    /// For a climatology: the name of each step, `Jan` or `DJF`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    labels: Vec<String>,
    /// Periods with incomplete data, steps of different lengths, and the like.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// When failed: why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    errors: Vec<FileProblem>,
}

impl ComputedStatus {
    /// `None` for unknown ids, and for aggregates that were not computed.
    fn new(id: &str, status: &Status) -> Option<Self> {
        let mut s = ComputedStatus {
            id: id.to_string(),
            status: String::new(),
            store: format!("{id}.zarr"),
            status_url: format!("/api/computed/{id}"),
            description: String::new(),
            steps: None,
            steps_read: None,
            dims: None,
            variables: None,
            dates: Vec::new(),
            labels: Vec::new(),
            warnings: Vec::new(),
            errors: Vec::new(),
        };
        match status {
            Status::Building { read, total, what } => {
                s.status = "computing".into();
                s.description = what.clone()?;
                s.steps = Some(*total);
                s.steps_read = Some(*read);
            }
            Status::Failed { problems, what, .. } => {
                s.status = "failed".into();
                s.description = what.clone()?;
                s.errors = problems
                    .list
                    .iter()
                    .map(|p| FileProblem {
                        file: p.file.as_ref().map(|f| f.display().to_string()),
                        reason: p.reason.clone(),
                    })
                    .collect();
            }
            Status::Ready(opened) => {
                let computed = opened.aggregate.computed.as_ref()?;
                s.status = "ready".into();
                s.description = computed.description.clone();
                s.dims = Some(opened.summary().0);
                s.variables = Some(compute::data_variables(&opened.loaded.dataset));
                s.dates = computed.dates.clone();
                s.labels = computed.labels.clone();
                s.warnings = opened.aggregate.warnings.clone();
            }
            Status::Unknown => return None,
        }
        Some(s)
    }
}

/// The input files a computation reads, from the aggregate it reads:
/// those of the variables in the range of steps, and those coordinates
/// come from. A computed dataset as input: all of its inputs.
fn computed_inputs(
    doc: &zarr_gateway_formats::aggregate::Aggregate,
    reads: &[(String, Option<std::ops::Range<u64>>)],
) -> Vec<zarr_gateway_formats::aggregate::InputFile> {
    use zarr_gateway_formats::aggregate::DataSpec;
    let mut used = std::collections::BTreeSet::new();
    for spec in &doc.arrays {
        match &spec.data {
            DataSpec::Stored { .. } => return doc.files.clone(),
            DataSpec::Values { .. } => {}
            DataSpec::File { file, .. } => {
                used.insert(*file);
            }
            DataSpec::Files { files } => {
                let Some((_, range)) = reads.iter().find(|(n, _)| *n == spec.name) else {
                    continue;
                };
                for &f in files {
                    let input = &doc.files[f];
                    if range
                        .as_ref()
                        .is_none_or(|r| input.start < r.end && r.start < input.start + input.steps)
                    {
                        used.insert(f);
                    }
                }
            }
        }
    }
    used.into_iter().map(|i| doc.files[i].clone()).collect()
}

/// What a request computes on: a loaded dataset, how it is named in the
/// id, its input files, and what to call it.
type Source = (
    Arc<cache::Loaded>,
    String,
    Option<Arc<aggregates::Opened>>,
    String,
);

impl AppState {
    /// The aggregate or file a computation reads, if `user` (when named)
    /// may read all of it. Blocking.
    fn compute_source(
        &self,
        aggregate: Option<&str>,
        path: Option<&str>,
        user: Option<&str>,
    ) -> Result<Source, (StatusCode, String)> {
        let mut checker = self.checker(user)?;
        match (aggregate, path) {
            (Some(_), Some(_)) => Err((
                StatusCode::BAD_REQUEST,
                "give aggregate or path, not both".into(),
            )),
            (None, None) => Err((StatusCode::BAD_REQUEST, "give aggregate or path".into())),
            (Some(id), None) => {
                let aggregates = self.aggregates.clone().ok_or((
                    StatusCode::NOT_IMPLEMENTED,
                    "aggregates are off on this gateway".to_string(),
                ))?;
                let missing = || (StatusCode::NOT_FOUND, "no such aggregate".to_string());
                if !aggregates::is_id(id) {
                    return Err(missing());
                }
                match aggregates.status(id) {
                    Ok(Status::Ready(opened)) => {
                        self.check_inputs(
                            checker.as_mut(),
                            opened.aggregate.files.iter().map(|f| f.path.as_path()),
                        )
                        .map_err(|(status, msg, _)| (status, msg))?;
                        Ok((
                            opened.loaded.clone(),
                            format!("aggregate:{id}"),
                            Some(opened),
                            format!("aggregate {id}"),
                        ))
                    }
                    Ok(Status::Building { .. }) => Err((
                        StatusCode::CONFLICT,
                        "the aggregate is still being built".into(),
                    )),
                    Ok(_) => Err(missing()),
                    Err(e) => Err((
                        dataset_status(&e, StatusCode::INTERNAL_SERVER_ERROR),
                        e.to_string(),
                    )),
                }
            }
            (None, Some(path)) => {
                let file = self.check_file_for(Path::new(path), checker.as_mut())?;
                let reader = checker.as_ref().and_then(access::Checker::reader);
                let loaded = read_as(&reader, || self.cache.get(&file))?.map_err(|e| {
                    (
                        dataset_status(&e, StatusCode::UNPROCESSABLE_ENTITY),
                        e.to_string(),
                    )
                })?;
                Ok((
                    loaded,
                    format!("file:{}", file.display()),
                    None,
                    format!("file {}", file.display()),
                ))
            }
        }
    }
}

/// Means over time or area of a joined store or a file.
///
/// Checks the request against the store's metadata and answers at once
/// while the data is read in the background, in the same slots as joins
/// (`aggregates.builds`). Poll the status until it is `ready`; the result is
/// a store of its own at `/a/{token}/{profile}/{id}.zarr`. The same request
/// gives the same id: the stored result if no input changed, otherwise a
/// new computation.
///
/// Means over time put steps together per `year`, `season`, `month` or
/// `day` (or `all`), each period on its own, or with `climatology` every
/// year's month or season together; each step counts by its length from
/// the time bounds. Means over area weight each cell by its area: from a
/// `cell_measures` variable, from one-dimensional latitude and longitude
/// (rotated or not), or equally on HEALPix. Missing values are left out.
#[utoipa::path(
    post,
    path = "/api/computed",
    security((), ("caller" = [])),
    tag = "computed",
    params(("token" = String, Query, description = "Local mode: the access token (`-` with `--no-token`); service mode: leave out and send `Authorization: Bearer`")),
    request_body = ComputedRequest,
    responses(
        (status = 201, description = "A computation started; `Location` is the status URL", body = ComputedStatus),
        (status = 200, description = "Already computed from unchanged inputs, or being computed", body = ComputedStatus),
        (status = 400, description = "The request does not fit the data; `errors` lists why"),
        (status = 401, description = "Missing or wrong token"),
        (status = 403, description = "The file is not under a served directory"),
        (status = 404, description = "No such aggregate or file"),
        (status = 409, description = "The aggregate is still being built"),
        (status = 413, description = "Reads more than `aggregates.compute_max_gb`"),
        (status = 501, description = "Aggregates are off: computed datasets are stored with them"),
    )
)]
async fn create_computed(
    State(state): State<Arc<AppState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    Extension(note): Extension<audit::Note>,
    axum::Json(request): axum::Json<ComputedRequest>,
) -> Response {
    note.event("computed");
    note.user(request.user.as_deref());
    if let Some(path) = &request.path {
        note.path(path);
    }
    if let Some(id) = &request.aggregate {
        note.aggregate(id);
    }
    let who = match state.authorize(&headers, &query) {
        Ok(who) => who,
        Err(response) => return *response,
    };
    who.note(&note);
    let user = match who.user(request.user.as_deref()) {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let Some(aggregates) = state.aggregates.clone() else {
        return aggregates_off();
    };
    if request.stat.as_deref().is_some_and(|s| s != "mean") {
        return error(
            StatusCode::BAD_REQUEST,
            "only `mean` can be computed for now",
        );
    }
    let time = match request.time.as_deref() {
        None => None,
        Some(t) => match serde_json::from_value::<compute::Per>(Value::from(t)) {
            Ok(per) => Some(per),
            Err(_) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    format!("time must be all, year, season, month or day, not {t:?}"),
                );
            }
        },
    };
    let range = match request.range {
        None => None,
        Some(r) if r.len() == 2 => {
            let r = [r[0].clone(), r[1].clone()];
            r.iter().any(Option::is_some).then_some(r)
        }
        Some(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "range must be [first, last], either may be null",
            );
        }
    };
    let mut variables = request.variables.clone();
    variables.sort();
    variables.dedup();
    let wanted = compute::Request {
        variables,
        time,
        climatology: request.climatology,
        area: request.area,
        range,
    };
    let runtime = tokio::runtime::Handle::current();
    let state2 = state.clone();
    let result =
        tokio::task::spawn_blocking(move || -> Result<(String, bool, Status), Box<Response>> {
            let (loaded, key, opened, source) = state2
                .compute_source(
                    request.aggregate.as_deref(),
                    request.path.as_deref(),
                    user.as_deref(),
                )
                .map_err(|(status, msg)| Box::new(error(status, msg)))?;
            let plan = compute::plan(&loaded.dataset, &wanted).map_err(|problems| {
                let errors = problems
                    .into_iter()
                    .map(|reason| FileProblem { file: None, reason })
                    .collect();
                Box::new(reject((
                    StatusCode::BAD_REQUEST,
                    "this cannot be computed".into(),
                    errors,
                )))
            })?;
            if let Some(limit) = aggregates.compute_limit()
                && plan.bytes > limit
            {
                return Err(Box::new(error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!(
                        "this reads {:.1} GB, more than the {:.1} GB this gateway computes at once \
(aggregates.compute_max_gb); choose a shorter range or fewer variables",
                        plan.bytes as f64 / 1e9,
                        limit as f64 / 1e9
                    ),
                )));
            }
            let files = match &opened {
                Some(opened) => computed_inputs(&opened.aggregate, &plan.reads()),
                None => {
                    let file = request
                        .path
                        .as_deref()
                        .map(PathBuf::from)
                        .unwrap_or_default();
                    let file = state2
                        .check_file(&file)
                        .map_err(|(s, m)| Box::new(error(s, m)))?;
                    let at = zarr_gateway_formats::identity_path(&file);
                    let identity = zarr_gateway_formats::file::FileIdentity::of(&at)
                        .map_err(|e| Box::new(error(StatusCode::NOT_FOUND, e.to_string())))?;
                    vec![zarr_gateway_formats::aggregate::InputFile {
                        path: at,
                        size: identity.size,
                        mtime_ns: identity.mtime_ns as i64,
                        start: 0,
                        steps: 0,
                    }]
                }
            };
            let id = aggregates::computed_id(&key, &wanted);
            let (steps, what) = (plan.steps, plan.description.clone());
            drop(plan);
            let reader = state2
                .reader(user.as_deref())
                .map_err(|(s, m)| Box::new(error(s, m)))?;
            let started = aggregates.compute(
                &id, loaded, wanted, files, source, steps, what, &runtime, reader,
            );
            let status = aggregates.status(&id).map_err(|e| {
                Box::new(error(
                    dataset_status(&e, StatusCode::INTERNAL_SERVER_ERROR),
                    e.to_string(),
                ))
            })?;
            Ok((id, started, status))
        })
        .await;
    let (id, started, status) = match result {
        Ok(Ok(found)) => found,
        Ok(Err(response)) => return *response,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    note.id(&id);
    let Some(body) = ComputedStatus::new(&id, &status) else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the computation vanished",
        );
    };
    let code = if started {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let mut response = (code, axum::Json(body)).into_response();
    if let Ok(location) = HeaderValue::from_str(&format!("/api/computed/{id}")) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

/// How a computation is going.
#[utoipa::path(
    get,
    path = "/api/computed/{id}",
    security((), ("caller" = [])),
    tag = "computed",
    params(
        ("id" = String, Path, description = "As returned by `POST /api/computed`"),
        ("token" = String, Query, description = "Local mode: the access token (`-` with `--no-token`); service mode: leave out and send `Authorization: Bearer`"),
    ),
    responses(
        (status = 200, description = "`computing` with `steps_read`, `ready` with dimensions, \
variables and dates, or `failed` with why", body = ComputedStatus),
        (status = 401, description = "Missing or wrong token"),
        (status = 404, description = "No such computed dataset: never asked for, deleted after \
going unused, or failed before the gateway restarted. Ask for it again."),
        (status = 409, description = "An input changed since it was computed; ask for it again"),
        (status = 501, description = "Aggregates are off"),
    )
)]
async fn computed_status(
    State(state): State<Arc<AppState>>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    Extension(note): Extension<audit::Note>,
) -> Response {
    note.refusals("computed-status");
    note.aggregate(&id);
    let who = match state.authorize(&headers, &query) {
        Ok(who) => who,
        Err(response) => return *response,
    };
    who.note(&note);
    let Some(aggregates) = state.aggregates.clone() else {
        return aggregates_off();
    };
    if !aggregates::is_id(&id) {
        return error(StatusCode::NOT_FOUND, "no such computed dataset");
    }
    let result = tokio::task::spawn_blocking(move || {
        aggregates
            .status(&id)
            .map(|status| ComputedStatus::new(&id, &status))
    })
    .await;
    match result {
        Ok(Ok(Some(body))) => axum::Json(body).into_response(),
        Ok(Ok(None)) => error(
            StatusCode::NOT_FOUND,
            "no such computed dataset; ask for it again",
        ),
        Ok(Err(e)) => error(
            dataset_status(&e, StatusCode::INTERNAL_SERVER_ERROR),
            e.to_string(),
        ),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// What a joined store or a file offers for computing.
///
/// Its time axis (first and last date, calendar, the usual step) and its
/// variables, each with whether it has time and where the weights of a
/// mean over area would come from, or why there are none. Reads the
/// metadata and the time coordinate only.
#[utoipa::path(
    get,
    path = "/api/computed/offer",
    security((), ("caller" = [])),
    tag = "computed",
    params(
        ("token" = String, Query, description = "Local mode: the access token (`-` with `--no-token`); service mode: leave out and send `Authorization: Bearer`"),
        ("aggregate" = Option<String>, Query, description = "Id of a joined or computed store"),
        ("path" = Option<String>, Query, description = "Or the absolute path of a file"),
        ("user" = Option<String>, Query, description = "Service mode: the user the request is for"),
    ),
    responses(
        (status = 200, description = "`time` and `variables`", body = Object),
        (status = 401, description = "Missing or wrong token"),
        (status = 404, description = "No such aggregate or file"),
        (status = 409, description = "The aggregate is still being built"),
    )
)]
async fn computed_offer(
    State(state): State<Arc<AppState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    Extension(note): Extension<audit::Note>,
) -> Response {
    note.event("offer");
    note.user(query.get("user").map(String::as_str));
    if let Some(path) = query.get("path") {
        note.path(path);
    }
    if let Some(id) = query.get("aggregate") {
        note.aggregate(id);
    }
    let who = match state.authorize(&headers, &query) {
        Ok(who) => who,
        Err(response) => return *response,
    };
    who.note(&note);
    let user = match who.user(query.get("user").map(String::as_str)) {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let result = tokio::task::spawn_blocking(move || {
        state
            .compute_source(
                query.get("aggregate").map(String::as_str),
                query.get("path").map(String::as_str),
                user.as_deref(),
            )
            .map(|(loaded, ..)| compute::offer(&loaded.dataset))
    })
    .await;
    match result {
        Ok(Ok(offer)) => axum::Json(offer).into_response(),
        Ok(Err((status, msg))) => error(status, msg),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// A Zarr v2 key of an aggregate: metadata as JSON, chunks as bytes.
///
/// Works like `/z/...`. Aggregates whose files all lie under public prefixes
/// need no token (`-`).
#[utoipa::path(
    get,
    path = "/a/{token}/{profile}/{path}",
    tag = "aggregates",
    params(
        ("token" = String, Path, description = "Access token; `-` for aggregates of public files"),
        ("profile" = String, Path, example = "python", description = "`python` or `browser`, as for `/z/`"),
        ("path" = String, Path, example = "3f2a9c0d41b87e65a1c0e9f4d2b7a815.zarr/.zmetadata",
         description = "`{id}.zarr`, then optionally `/` and a Zarr v2 key"),
    ),
    responses(
        (status = 200, description = "Metadata (JSON) or chunk (bytes), as for `/z/`"),
        (status = 304, description = "Unchanged since the `If-None-Match` ETag"),
        (status = 401, description = "Missing or wrong token; without it, every other failure \
is reported as 401"),
        (status = 404, description = "No such aggregate or key, or the aggregate could not be built"),
        (status = 409, description = "An input file changed since the aggregate was built; ask for it again"),
        (status = 503, description = "Still building; `Retry-After` says when to try again"),
    )
)]
async fn aggregate_path(
    State(state): State<Arc<AppState>>,
    UrlPath((token, profile, path)): UrlPath<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Ok(profile) = profile.parse::<Profile>() else {
        return error(
            StatusCode::NOT_FOUND,
            "profile must be 'python' or 'browser'",
        );
    };
    let authed = state.token_ok(Some(&token));
    let path = path.strip_suffix('/').unwrap_or(&path);
    let (store, key) = path.split_once('/').unwrap_or((path, ""));
    let Some(id) = store
        .strip_suffix(".zarr")
        .filter(|id| aggregates::is_id(id))
    else {
        return if authed {
            error(
                StatusCode::NOT_FOUND,
                "expected /a/{token}/{profile}/{id}.zarr/{key}",
            )
        } else {
            unauthorized()
        };
    };
    let access = authed.then_some(Access::Private);
    serve_aggregate(
        &state,
        id.to_string(),
        profile,
        key.to_string(),
        access,
        None,
        method,
        headers,
    )
    .await
}

/// Serve `key` of the aggregate `id`. `access` says how the caller got in;
/// `None`: only if all its files are public, and without saying why not.
#[allow(clippy::too_many_arguments)]
async fn serve_aggregate(
    state: &Arc<AppState>,
    id: String,
    profile: Profile,
    key: String,
    access: Option<Access>,
    reader: Option<Arc<access::Identity>>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let hidden = access.is_none();
    let Some(aggregates) = state.aggregates.clone() else {
        return if hidden {
            unauthorized()
        } else {
            aggregates_off()
        };
    };
    let status = match tokio::task::spawn_blocking(move || aggregates.status(&id)).await {
        Ok(Ok(status)) => status,
        Ok(Err(_)) if hidden => return unauthorized(),
        Ok(Err(e)) => {
            return error(
                dataset_status(&e, StatusCode::INTERNAL_SERVER_ERROR),
                e.to_string(),
            );
        }
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let opened = match status {
        Status::Ready(opened) => opened,
        _ if hidden => return unauthorized(),
        Status::Building { .. } => {
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::RETRY_AFTER, "2")
                .body(Body::from("the aggregate is still building"))
                .unwrap();
        }
        Status::Failed { .. } => {
            return error(
                StatusCode::NOT_FOUND,
                "the aggregate could not be built; its status says why",
            );
        }
        Status::Unknown => {
            return error(StatusCode::NOT_FOUND, "no such aggregate; ask for it again");
        }
    };
    if matches!(
        access,
        Some(Access::Link {
            public_only: true,
            ..
        })
    ) && !opened.public
    {
        return error(
            StatusCode::GONE,
            "this link outlives the data's public prefix",
        );
    }
    let access = match access {
        Some(access) => access,
        None if opened.public => Access::Public,
        None => return unauthorized(),
    };
    let loaded = opened.loaded.clone();
    serve_with(profile, key, access, reader, method, headers, move || {
        Ok(loaded)
    })
    .await
}

/// Who may read a response, which decides its `Cache-Control`.
#[derive(Clone, Copy)]
enum Access {
    /// Needed the token.
    Private,
    /// Under a public prefix.
    Public,
    /// Through a signed link; caches must not keep it past the expiry.
    /// `public_only`: a link of service mode that never expires, valid only
    /// while its data is public.
    Link {
        expires: Option<u64>,
        public_only: bool,
    },
}

impl Access {
    fn cache_control(self, is_chunk: bool) -> String {
        let max_age: u64 = if is_chunk { 600 } else { 60 };
        match self {
            Self::Private => format!("private, max-age={max_age}"),
            Self::Public => format!("public, max-age={max_age}"),
            Self::Link { expires, .. } => {
                let left = expires.map_or(max_age, |e| e.saturating_sub(links::now()));
                format!("public, max-age={}", max_age.min(left))
            }
        }
    }
}

fn unauthorized() -> Response {
    error(StatusCode::UNAUTHORIZED, "missing or wrong token")
}

/// A served body: bytes, content type, ETag, and whether it is a chunk.
struct Served {
    body: Vec<u8>,
    content_type: &'static str,
    etag: String,
    is_chunk: bool,
}

type Lookup = Result<Option<Served>, (StatusCode, String)>;

fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    let msg = msg.into();
    let mut response = (status, msg.clone()).into_response();
    response.extensions_mut().insert(audit::ErrorMessage(msg));
    response
}

/// Serve `key` of the dataset in `path`; an empty key is `.zmetadata`.
#[allow(clippy::too_many_arguments)]
async fn serve_key(
    state: Arc<AppState>,
    profile: Profile,
    path: PathBuf,
    key: String,
    access: Access,
    reader: Option<Arc<access::Identity>>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let load = move || {
        state.cache.get(&path).map_err(|e| {
            (
                dataset_status(&e, StatusCode::UNPROCESSABLE_ENTITY),
                e.to_string(),
            )
        })
    };
    serve_with(profile, key, access, reader, method, headers, load).await
}

/// Serve `key` of the dataset `load` gives (a file or an aggregate); an
/// empty key is `.zmetadata`.
async fn serve_with<L>(
    profile: Profile,
    key: String,
    access: Access,
    reader: Option<Arc<access::Identity>>,
    method: Method,
    headers: HeaderMap,
    load: L,
) -> Response
where
    L: FnOnce() -> Result<Arc<cache::Loaded>, (StatusCode, String)> + Send + 'static,
{
    let key = if key.is_empty() {
        ".zmetadata".to_string()
    } else {
        key
    };
    // As root, everything that opens files (a dataset, an aggregate's
    // inputs) happens as `reader`.
    let result = tokio::task::spawn_blocking(move || -> Lookup {
        read_as(&reader, move || lookup(profile, &key, load)).and_then(|found| found)
    })
    .await;
    serve_found(result, access, method, headers)
}

/// Find `key` in the dataset `load` gives. Blocking.
fn lookup<L>(profile: Profile, key: &str, load: L) -> Lookup
where
    L: FnOnce() -> Result<Arc<cache::Loaded>, (StatusCode, String)>,
{
    let key = key.to_string();
    {
        let loaded = load()?;
        let view = loaded.view(profile);
        let etag = format!("\"{}-{}-{}\"", loaded.identity.tag(), profile, key);
        if let Some(doc) = view.document(&key) {
            let body = serde_json::to_vec(&doc).unwrap_or_default();
            return Ok(Some(Served {
                body,
                content_type: "application/json",
                etag,
                is_chunk: false,
            }));
        }
        // Chunk key: "<array>/<chunk>".
        let Some((array_name, chunk_key)) = key.rsplit_once('/') else {
            return Ok(None);
        };
        let Some(array) = loaded.dataset.arrays.get(array_name) else {
            return Ok(None);
        };
        let Some(idx) = array.parse_chunk_key(chunk_key) else {
            return Ok(None);
        };
        let plan = &view.served[array_name];
        match encode_chunk(array, plan, &idx) {
            Ok(Some(body)) => Ok(Some(Served {
                body,
                content_type: "application/octet-stream",
                etag,
                is_chunk: true,
            })),
            Ok(None) => Ok(None),
            Err(e) => Err((
                dataset_status(&e, StatusCode::INTERNAL_SERVER_ERROR),
                format!("{array_name}/{chunk_key}: {e}"),
            )),
        }
    }
}

/// The response for what [`lookup`] found.
fn serve_found(
    result: Result<Lookup, tokio::task::JoinError>,
    access: Access,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Served {
        body,
        content_type,
        etag,
        is_chunk,
    } = match result {
        Ok(Ok(Some(found))) => found,
        Ok(Ok(None)) => return error(StatusCode::NOT_FOUND, "no such key"),
        Ok(Err((status, msg))) => {
            tracing::warn!("{msg}");
            return error(status, msg);
        }
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == etag)
    {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .body(Body::empty())
            .unwrap();
    }
    let cache_control = access.cache_control(is_chunk);
    let len = body.len();
    let mut response = if method == Method::HEAD {
        Response::new(Body::empty())
    } else {
        Response::new(Body::from(body))
    };
    let h = response.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(v) = HeaderValue::from_str(&cache_control) {
        h.insert(header::CACHE_CONTROL, v);
    }
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if let Ok(v) = HeaderValue::from_str(&etag) {
        h.insert(header::ETAG, v);
    }
    response
}

/// JSON summary of how a dataset is served, used by `inspect --json`.
pub fn describe(
    dataset: &zarr_gateway_core::Dataset,
    encoding: &zarr_gateway_core::EncodingOptions,
) -> Value {
    let arrays: Vec<Value> = dataset
        .arrays
        .values()
        .map(|a| {
            let plans: serde_json::Map<String, Value> = Profile::ALL
                .iter()
                .map(|p| {
                    let plan = p.plan(a, encoding);
                    (
                        p.as_str().to_string(),
                        json!({
                            "mode": plan.mode.as_str(),
                            "encoding": plan.encoding.describe(),
                            "dtype": plan.dtype.zarr_v2(),
                        }),
                    )
                })
                .collect();
            json!({
                "name": a.name,
                "dims": a.dims,
                "shape": a.shape,
                "chunks": a.chunks,
                "dtype": a.dtype.zarr_v2(),
                "chunks_total": a.num_chunks(),
                "stored": a.source.native_encoding().map(|e| e.describe()),
                "source": a.source.describe(),
                "served": plans,
            })
        })
        .collect();
    json!({
        "format": dataset.format,
        "attrs": dataset.attrs,
        "arrays": arrays,
        "warnings": dataset.warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_logs_hide_secrets() {
        let shown = |uri: &str| hide_secrets(&uri.parse().unwrap());
        assert_eq!(
            shown("/z/abc123/python/work/tas.zarr/.zmetadata"),
            "/z/***/python/work/tas.zarr/.zmetadata"
        );
        assert_eq!(
            shown("/a/abc123/browser/0264.zarr/tas/0.0.0"),
            "/a/***/browser/0264.zarr/tas/0.0.0"
        );
        assert_eq!(
            shown("/s/eyJwIjoi.sig/python/.zmetadata"),
            "/s/***/python/.zmetadata"
        );
        assert_eq!(
            shown("/z/-/python/pool/era5.zarr/.zattrs"),
            "/z/-/python/pool/era5.zarr/.zattrs"
        );
        assert_eq!(
            shown("/api/aggregates/0264?token=abc123"),
            "/api/aggregates/0264?token=***"
        );
        assert_eq!(
            shown("/?path=/work/x.nc&token=abc&join=a"),
            "/?path=/work/x.nc&token=***&join=a"
        );
        assert_eq!(shown("/docs"), "/docs");
    }

    fn state(roots: &[&Path], token: Option<&str>) -> AppState {
        AppState {
            roots: roots.iter().map(|r| Root::new(r).unwrap()).collect(),
            public: Vec::new(),
            token: token.map(str::to_string),
            callers: Callers::default(),
            users: access::Users::new(1000),
            audit: audit::Sink::Memory(Default::default()),
            allow_from: Vec::new(),
            root: None,
            links: Links {
                key: None,
                default_expiry: Expiry::Days(7.0),
                max_expiry: Expiry::Days(30.0),
            },
            cache: DatasetCache::default(),
            stores: store_cache(),
            aggregates: None,
        }
    }

    /// A CMOR-like tree: day/{clh,cll,clt}/v1/*.nc, and `link` to day.
    fn cmor_tree() -> (tempfile::TempDir, AppState, String) {
        let dir = tempfile::tempdir().unwrap();
        for (var, years) in [("clh", 2), ("cll", 1), ("clt", 1)] {
            let d = dir.path().join("day").join(var).join("v1");
            std::fs::create_dir_all(&d).unwrap();
            for y in 0..years {
                std::fs::write(d.join(format!("{var}_{}.nc", 2020 + y)), b"").unwrap();
            }
        }
        std::os::unix::fs::symlink(dir.path().join("day"), dir.path().join("link")).unwrap();
        let root = dir.path().canonicalize().unwrap().display().to_string();
        let state = state(&[dir.path()], Some("t"));
        (dir, state, root)
    }

    fn names(found: &[PathBuf]) -> Vec<String> {
        found
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn patterns_with_braces_and_exclusions() {
        let (_dir, state, root) = cmor_tree();
        let expand = |files: &[String], patterns: &[String]| state.expand(files, patterns, 100);
        let ok = |patterns: &[String]| names(&expand(&[], patterns).unwrap());
        let refused = |files: &[String], patterns: &[String]| {
            let (status, message, errors) = expand(files, patterns).unwrap_err();
            let reasons: Vec<String> = errors
                .iter()
                .map(|e| format!("{}: {}", e.file.as_deref().unwrap_or(""), e.reason))
                .collect();
            (status, message, reasons.join("\n"))
        };

        // Braces.
        assert_eq!(
            ok(&[format!("{root}/day/{{cll,clt}}/v1/*.nc")]),
            ["cll_2020.nc", "clt_2020.nc"]
        );
        // Everything but clh, with the exclusion before or after.
        let all = format!("{root}/day/*/v1/*.nc");
        let no_clh = format!("!{root}/day/clh/*/*.nc");
        assert_eq!(
            ok(&[all.clone(), no_clh.clone()]),
            ["cll_2020.nc", "clt_2020.nc"]
        );
        assert_eq!(
            ok(&[no_clh.clone(), all.clone()]),
            ["cll_2020.nc", "clt_2020.nc"]
        );
        // One year of clh only, and exclusions with braces.
        assert_eq!(
            ok(&[all.clone(), format!("!{root}/day/clh/v1/clh_2021.nc")]),
            ["clh_2020.nc", "cll_2020.nc", "clt_2020.nc"]
        );
        assert_eq!(
            ok(&[all.clone(), format!("!{root}/day/{{clh,cll}}/*/*.nc")]),
            ["clt_2020.nc"]
        );
        // Overlapping exclusions each exclude something.
        assert_eq!(
            ok(&[
                all.clone(),
                no_clh.clone(),
                format!("!{root}/day/clh/v1/clh_2020.nc")
            ]),
            ["cll_2020.nc", "clt_2020.nc"]
        );
        // Through a symlink either way.
        assert_eq!(
            ok(&[all.clone(), format!("!{root}/link/clh/*/*.nc")]),
            ["cll_2020.nc", "clt_2020.nc"]
        );
        assert_eq!(
            ok(&[format!("{root}/link/*/v1/*.nc"), no_clh.clone()]),
            ["cll_2020.nc", "clt_2020.nc"]
        );
        // An exclusion among the files.
        let files = [
            format!("{root}/day/cll/v1/cll_2020.nc"),
            format!("{root}/day/clt/v1/clt_2020.nc"),
            format!("!{root}/day/clt/*/*.nc"),
        ];
        assert_eq!(names(&expand(&files, &[]).unwrap()), ["cll_2020.nc"]);

        // An exclusion that excludes nothing is refused, like a pattern
        // that matches nothing.
        let (status, _, why) = refused(&[], &[all.clone(), format!("!{root}/day/tas/*/*.nc")]);
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(why.contains("/day/tas/*/*.nc: excludes no file"), "{why}");
        let (_, message, _) = refused(&[], &[format!("{root}/day/clh/*/*.nc"), no_clh.clone()]);
        assert!(message.contains("leave no file"), "{message}");
        // A missing alternative is named.
        let (_, _, why) = refused(&[], &[format!("{root}/day/{{clh,tas}}/v1/*.nc")]);
        assert!(
            why.contains("/day/tas/v1/*.nc: no data files match"),
            "{why}"
        );
        assert!(!why.contains("/day/clh/"), "{why}");
        // Regular expressions get a hint.
        let (_, _, why) = refused(&[], &[format!("{root}/day/^clh/v1/*.nc")]);
        assert!(why.contains("not regular expressions"), "{why}");
        let (_, _, why) = refused(&[], &[format!("{root}/day/{{clh,tas/v1/*.nc")]);
        assert!(why.contains("bad pattern: `{` at position"), "{why}");
        // Exclusions are checked like patterns.
        let (_, _, why) = refused(&[], &[all.clone(), "!day/clh/*.nc".to_string()]);
        assert!(why.contains("must be absolute"), "{why}");
    }

    #[test]
    fn previews_name_what_each_entry_matches() {
        let (_dir, state, root) = cmor_tree();
        let all = format!("{root}/day/*/v1/*.nc");
        let no_clh = format!("!{root}/day/clh/v1/*.nc");
        let typo = format!("!{root}/day/tas/*/*.nc");
        let preview = state
            .preview(&[], &[all.clone(), no_clh.clone(), typo.clone()], 100)
            .unwrap();
        assert_eq!((preview.files, preview.max_files), (2, 100));
        let [pattern, exclusion, nothing] = &preview.entries[..] else {
            panic!("{preview:?}")
        };
        assert_eq!(
            (pattern.entry.as_str(), pattern.kind),
            (all.as_str(), EntryKind::Pattern)
        );
        assert_eq!((pattern.files, pattern.excluded), (4, 2));
        let groups = pattern.groups.as_ref().unwrap();
        let shown: Vec<(&str, usize, usize)> = groups
            .iter()
            .map(|g| (g.name.as_str(), g.files, g.excluded))
            .collect();
        assert_eq!(shown, [("clh", 2, 2), ("cll", 1, 0), ("clt", 1, 0)]);
        assert_eq!(groups[0].excluded_by, std::slice::from_ref(&no_clh));
        assert_eq!(
            (exclusion.kind, exclusion.files, exclusion.problems.len()),
            (EntryKind::Exclusion, 2, 0)
        );
        assert_eq!(nothing.problems[0].reason, "excludes no file");

        // Braces group by their alternatives; a file has no groups.
        let file = format!("{root}/day/cll/v1/cll_2020.nc");
        let preview = state
            .preview(
                std::slice::from_ref(&file),
                &[format!("{root}/day/{{clh,clt}}/v1/*.nc")],
                100,
            )
            .unwrap();
        assert_eq!(preview.files, 4);
        assert_eq!(preview.entries[0].kind, EntryKind::File);
        assert!(preview.entries[0].groups.is_none());
        let names: Vec<&str> = preview.entries[1]
            .groups
            .as_ref()
            .unwrap()
            .iter()
            .map(|g| g.name.as_str())
            .collect();
        assert_eq!(names, ["clh", "clt"]);

        // A `*` in the file name groups nothing: no list.
        let preview = state
            .preview(&[], &[format!("{root}/day/clh/v1/*.nc")], 100)
            .unwrap();
        assert!(preview.entries[0].groups.is_none() && preview.entries[0].names.is_none());

        // Problems are listed, not refused.
        let preview = state
            .preview(&[], &[format!("{root}/day/^clh/v1/*.nc")], 100)
            .unwrap();
        assert_eq!(preview.files, 0);
        assert!(
            preview.entries[0].problems[0]
                .reason
                .contains("not regular expressions")
        );
    }

    #[test]
    fn previews_count_names_beyond_the_most_listed() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..=MOST_GROUPS {
            let d = dir.path().join(format!("v{i:04}"));
            std::fs::create_dir(&d).unwrap();
            std::fs::write(d.join("a.nc"), b"").unwrap();
            std::fs::write(d.join("b.nc"), b"").unwrap();
        }
        let state = state(&[dir.path()], Some("t"));
        let pattern = format!("{}/*/*.nc", dir.path().display());
        let preview = state.preview(&[], &[pattern], 10_000).unwrap();
        let entry = &preview.entries[0];
        assert_eq!(
            (entry.files, entry.names),
            (2 * (MOST_GROUPS + 1), Some(MOST_GROUPS + 1))
        );
        assert!(entry.groups.is_none());
    }

    #[test]
    fn tokens() {
        let dir = tempfile::tempdir().unwrap();
        let with = state(&[dir.path()], Some("secret"));
        assert!(with.token_ok(Some("secret")));
        assert!(!with.token_ok(Some("secreT")));
        assert!(!with.token_ok(Some(NO_TOKEN)));
        assert!(!with.token_ok(None));
        let without = state(&[dir.path()], None);
        assert!(without.token_ok(Some(NO_TOKEN)));
        assert!(!without.token_ok(Some("anything")));
    }

    /// URL path for `file` (absolute), as the portal builds it.
    fn url(file: &Path, key: &str) -> String {
        let p = file.to_str().unwrap().trim_start_matches('/');
        if key.is_empty() {
            format!("{p}.zarr")
        } else {
            format!("{p}.zarr/{key}")
        }
    }

    #[test]
    fn resolve_stays_inside_allowed_directories() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(a.join("sub")).unwrap();
        std::fs::create_dir_all(b.join("run.zarr")).unwrap();
        std::fs::write(a.join("sub/x.nc"), b"CDF\x01").unwrap();
        std::fs::write(b.join("run.zarr/y.nc"), b"CDF\x01").unwrap();
        std::fs::write(base.join("outside.nc"), b"CDF\x01").unwrap();
        std::os::unix::fs::symlink(base.join("outside.nc"), a.join("link.nc")).unwrap();
        let s = state(&[&a, &b], None);
        let status = |p: &str| s.resolve(p).unwrap_err().0;

        let (file, key) = s.resolve(&url(&a.join("sub/x.nc"), "tas/0.0")).unwrap();
        assert_eq!((file, key.as_str()), (a.join("sub/x.nc"), "tas/0.0"));
        let (file, key) = s.resolve(&url(&b.join("run.zarr/y.nc"), "")).unwrap();
        assert_eq!((file, key.as_str()), (b.join("run.zarr/y.nc"), ""));
        assert!(s.resolve(&(url(&a.join("sub/x.nc"), "") + "/")).is_ok());

        let forbidden = StatusCode::FORBIDDEN;
        assert_eq!(status(&url(&base.join("outside.nc"), "")), forbidden);
        assert_eq!(status(&url(&base.join("missing.nc"), "")), forbidden);
        assert_eq!(status(&url(&a.join("link.nc"), "")), forbidden);
        assert_eq!(status(&url(&a.join("../outside.nc"), "")), forbidden);
        assert_eq!(status("etc/passwd.zarr"), forbidden);
        assert_eq!(
            status(&url(&a.join("sub/x.nc"), "").replace("/sub/", "//sub/")),
            forbidden
        );

        assert_eq!(
            status(&url(&a.join("missing.nc"), "")),
            StatusCode::NOT_FOUND
        );
        assert_eq!(status(&url(&a.join("sub"), "")), StatusCode::NOT_FOUND);
        // No `.zarr` anywhere: not a dataset URL at all.
        assert_eq!(
            status(&a.join("sub/x.nc").to_str().unwrap()[1..]),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn roots_accept_the_given_and_the_resolved_form() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("x.nc"), b"CDF\x01").unwrap();
        let alias = dir.path().canonicalize().unwrap().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let s = state(&[&alias], None);
        assert_eq!(
            s.resolve(&url(&alias.join("x.nc"), "")).unwrap().0,
            real.join("x.nc")
        );
        assert_eq!(
            s.resolve(&url(&real.join("x.nc"), "")).unwrap().0,
            real.join("x.nc")
        );
    }

    #[test]
    fn public_prefixes_and_checked_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(base.join("pub")).unwrap();
        std::fs::write(base.join("pub/p.nc"), b"CDF\x01").unwrap();
        std::fs::write(base.join("x.nc"), b"CDF\x01").unwrap();
        let mut s = state(&[&base], Some("t"));
        s.public = vec![Root::new(&base.join("pub")).unwrap()];
        assert!(s.is_public(&base.join("pub/p.nc")));
        assert!(!s.is_public(&base.join("x.nc")));
        assert!(s.lexically_public(&url(&base.join("pub/missing.nc"), "")));
        assert!(!s.lexically_public(&url(&base.join("x.nc"), "")));
        assert_eq!(s.check_file(&base.join("x.nc")).unwrap(), base.join("x.nc"));
        assert_eq!(
            s.check_file(Path::new("/etc/hostname")).unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            s.check_file(Path::new("x.nc")).unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            s.check_file(&base.join("nope.nc")).unwrap_err().0,
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn public_prefix_must_be_inside_a_root() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let config = |public: &Path| Config {
            roots: vec![a.clone()],
            public: vec![public.to_path_buf()],
            ..Config::default()
        };
        assert!(router(config(&a)).is_ok());
        let err = router(config(&b)).unwrap_err().to_string();
        assert!(err.contains("not inside a served directory"), "{err}");
    }

    #[test]
    fn links_need_a_long_enough_key() {
        let dir = tempfile::tempdir().unwrap();
        let config = |key: Option<Vec<u8>>| Config {
            roots: vec![dir.path().to_path_buf()],
            links: LinkSettings {
                allow_public: true,
                key,
                ..LinkSettings::default()
            },
            ..Config::default()
        };
        assert!(router(config(None)).is_err());
        assert!(router(config(Some(vec![1; 8]))).is_err());
        assert!(router(config(Some(vec![1; 32]))).is_ok());
    }

    fn two_callers() -> Callers {
        let caller = |name: &str, tokens: &[&str]| {
            callers::Caller::new(
                name,
                tokens.iter().map(|t| callers::hash_token(t)).collect(),
            )
        };
        Callers::new(vec![
            caller("freva-a", &["zgc_a1", "zgc_a2"]),
            caller("freva-b", &["zgc_b"]),
        ])
        .unwrap()
    }

    #[test]
    fn service_mode_needs_links_and_no_token() {
        let dir = tempfile::tempdir().unwrap();
        let config = |token: Option<&str>, key: Option<Vec<u8>>| Config {
            roots: vec![dir.path().to_path_buf()],
            token: token.map(str::to_string),
            callers: two_callers(),
            allow_from: vec![net::Net::parse("127.0.0.1").unwrap()],
            links: LinkSettings {
                allow_public: key.is_some(),
                key,
                ..LinkSettings::default()
            },
            ..Config::default()
        };
        assert!(router(config(None, Some(vec![1; 32]))).is_ok());
        let mut open = config(None, Some(vec![1; 32]));
        open.allow_from.clear();
        let err = router(open).unwrap_err().to_string();
        assert!(err.contains("allow_from"), "{err}");
        let err = router(config(Some("t"), Some(vec![1; 32])))
            .unwrap_err()
            .to_string();
        assert!(err.contains("exclude each other"), "{err}");
        let err = router(config(None, None)).unwrap_err().to_string();
        assert!(err.contains("needs signed links"), "{err}");
    }

    #[test]
    fn callers_authenticate_with_a_bearer_header_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&[dir.path()], None);
        state.callers = two_callers();
        let headers = |value: Option<&str>| {
            let mut h = HeaderMap::new();
            if let Some(v) = value {
                h.insert(header::AUTHORIZATION, HeaderValue::from_str(v).unwrap());
            }
            h
        };
        let none = std::collections::HashMap::new();
        let who = |value: Option<&str>| state.authorize(&headers(value), &none);
        let name = |who: Who| match who {
            Who::Caller(c) => c.name.clone(),
            Who::Local => "local".into(),
        };
        assert_eq!(name(who(Some("Bearer zgc_a1")).unwrap()), "freva-a");
        assert_eq!(name(who(Some("Bearer zgc_a2")).unwrap()), "freva-a");
        assert_eq!(name(who(Some("Bearer zgc_b")).unwrap()), "freva-b");
        for wrong in [
            None,
            Some("Bearer zgc_c"),
            Some("Basic zgc_a1"),
            Some("zgc_a1"),
        ] {
            let response = who(wrong).unwrap_err();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
        }
        // A token in the URL is refused, even a valid one with the header.
        let query = std::collections::HashMap::from([("token".to_string(), "zgc_a1".to_string())]);
        let response = state
            .authorize(&headers(Some("Bearer zgc_a1")), &query)
            .unwrap_err();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // Local mode is unchanged.
        let local = super::tests::state(&[dir.path()], Some("secret"));
        let query = std::collections::HashMap::from([("token".to_string(), "secret".to_string())]);
        assert_eq!(
            local.authorize(&HeaderMap::new(), &query).unwrap(),
            Who::Local
        );
        assert!(local.authorize(&HeaderMap::new(), &none).is_err());
    }

    #[test]
    fn root_mode_needs_service_mode_and_a_public_user_where_used() {
        let settings = RootSettings::default();
        let err = root_mode(&settings, &Callers::default(), 1000)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("only in service mode"), "{err}");
        let mut plain = callers::Caller::new("plain", vec![[3; 32]]);
        plain.per_user = false;
        let with_plain = Callers::new(vec![plain]).unwrap();
        let err = root_mode(&settings, &with_plain, 1000)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("public_user"), "{err}");
        let unknown = RootSettings {
            public_user: Some("no-such-user-zg".into()),
            ..RootSettings::default()
        };
        let err = root_mode(&unknown, &with_plain, 1000)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("unknown user"), "{err}");
        assert!(root_mode(&settings, &two_callers(), 1000).is_ok());
    }

    #[test]
    fn users_fit_the_caller() {
        let per_user = Who::Caller(Arc::new(callers::Caller::new("freva", vec![[0; 32]])));
        let mut plain = callers::Caller::new("waterpark", vec![[1; 32]]);
        plain.per_user = false;
        let plain = Who::Caller(Arc::new(plain));
        let status = |r: Result<Option<String>, Box<Response>>| r.unwrap_err().status();
        assert_eq!(
            per_user.user(Some("k204230")).unwrap().as_deref(),
            Some("k204230")
        );
        assert_eq!(status(per_user.user(None)), StatusCode::BAD_REQUEST);
        assert_eq!(
            status(per_user.user(Some("../etc"))),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(plain.user(None).unwrap(), None);
        assert_eq!(status(plain.user(Some("k204230"))), StatusCode::BAD_REQUEST);
        assert_eq!(Who::Local.user(None).unwrap(), None);
        assert_eq!(
            status(Who::Local.user(Some("k204230"))),
            StatusCode::BAD_REQUEST
        );

        let claims = Claims::new(Path::new("/x.nc"), 1, Expiry::Never);
        assert_eq!(Who::Local.claims(claims.clone(), None, false), claims);
        let v2 = per_user.claims(claims, Some("k204230"), false);
        assert_eq!(
            (v2.v, v2.k.as_deref(), v2.u.as_deref()),
            (2, Some("freva"), Some("k204230"))
        );
    }

    #[test]
    fn link_urls_end_in_zarr() {
        let (browser, python) = link_urls("L.S", Path::new("/w/a b.nc"));
        assert_eq!(browser, "/s/L.S/browser/a%20b.zarr");
        assert_eq!(python, "/s/L.S/python/a%20b.zarr");
    }

    #[test]
    fn store_names_replace_known_extensions() {
        assert_eq!(store_name("tas.nc"), "tas.zarr");
        assert_eq!(store_name("ICMGGa1.grib2"), "ICMGGa1.zarr");
        assert_eq!(store_name("x.H5"), "x.zarr");
        assert_eq!(store_name("run.2020.nc4"), "run.2020.zarr");
        assert_eq!(store_name("ICMGG+000000"), "ICMGG+000000.zarr");
        assert_eq!(store_name("data.bin"), "data.bin.zarr");
        assert_eq!(store_name(".nc"), ".nc.zarr");
    }

    #[test]
    fn store_names_resolve_to_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        for name in [
            "tas.nc",
            "pr.grib2",
            "ICMGG+000000",
            "both.nc",
            "both.grib2",
            "odd.bin",
        ] {
            std::fs::write(base.join(name), b"CDF\x01").unwrap();
        }
        std::os::unix::fs::symlink(base.join("tas.nc"), base.join("tas.nc4")).unwrap();
        let s = state(&[&base], None);
        let at = |name: &str| format!("{}/{name}/x/0.0", &base.to_str().unwrap()[1..]);
        let file = |name: &str| s.resolve(&at(name));

        assert_eq!(
            file("tas.zarr").unwrap(),
            (base.join("tas.nc"), "x/0.0".into())
        );
        assert_eq!(file("pr.zarr").unwrap().0, base.join("pr.grib2"));
        assert_eq!(
            file("ICMGG+000000.zarr").unwrap().0,
            base.join("ICMGG+000000")
        );
        // The explicit form still works, and is the way out of ambiguity.
        assert_eq!(file("tas.nc.zarr").unwrap().0, base.join("tas.nc"));
        assert_eq!(file("odd.bin.zarr").unwrap().0, base.join("odd.bin"));
        let (status, msg) = file("both.zarr").unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            msg.contains("both.nc") && msg.contains("both.grib2"),
            "{msg}"
        );
        assert_eq!(file("both.grib2.zarr").unwrap().0, base.join("both.grib2"));
        assert_eq!(file("missing.zarr").unwrap_err().0, StatusCode::NOT_FOUND);
    }

    #[test]
    fn normalize_is_lexical() {
        assert_eq!(normalize(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
        assert_eq!(normalize(Path::new("/../a")), PathBuf::from("/a"));
    }
}
