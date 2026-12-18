//! `zarr-gateway`: serve netCDF, HDF5 and GRIB files as Zarr, on demand.

mod config;
mod logging;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};
use zarr_gateway_core::Profile;

#[derive(Parser)]
#[command(name = "zarr-gateway", version, about)]
struct Cli {
    /// Log more: -v for info (builds, cleanup), -vv for debug (every request
    /// and every file a build reads). Overrides ZARR_GATEWAY_LOG and the
    /// config file's log_level.
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the supported files under one or more directories (local mode).
    ///
    /// A file is requested by its absolute path with the extension replaced
    /// by `.zarr`, e.g. /work/run1/tas.nc as
    /// http://HOST/z/TOKEN/{python|browser}/work/run1/tas.zarr
    ///
    /// Settings come from the config file, if given; options and DIR
    /// arguments given here take precedence.
    Serve {
        /// Directories whose files may be served (replace `dirs` from the config).
        #[arg(value_name = "DIR")]
        dirs: Vec<PathBuf>,
        /// TOML config file: token, directories, public prefixes, links.
        #[arg(long, short, env = "ZARR_GATEWAY_CONFIG")]
        config: Option<PathBuf>,
        /// Prefix anyone may read without a token; repeat for several. Each must
        /// lie inside a served directory (replace `public` from the config).
        #[arg(long, short = 'p', value_name = "DIR")]
        public: Vec<PathBuf>,
        /// Address to listen on [default: 127.0.0.1:8321]. Port 0 picks a free port.
        #[arg(long, short = 'b', env = "ZARR_GATEWAY_BIND")]
        bind: Option<SocketAddr>,
        /// Access token (default: from the config, else a random one).
        #[arg(
            long,
            short = 't',
            env = "ZARR_GATEWAY_TOKEN",
            conflicts_with = "no_token"
        )]
        token: Option<String>,
        /// Run without a token. Only allowed on a loopback address.
        #[arg(long)]
        no_token: bool,
        /// Compressor when chunks are re-encoded for python clients
        /// [default: from the config, else lz4].
        #[arg(long, value_name = "zlib|lz4|zstd")]
        python_codec: Option<zarr_gateway_core::Codec>,
        /// Uncompressed data for python clients: compress it with the python
        /// codec, or send it as stored [default: from the config, else compress].
        #[arg(long, value_name = "compress|pass-through")]
        python_raw: Option<zarr_gateway_core::RawPolicy>,
        /// Compressed data (zlib, shuffle) for python clients: send it as
        /// stored, or re-encode it with the python codec [default: from the
        /// config, else pass-through].
        #[arg(long, value_name = "pass-through|reencode")]
        python_native: Option<zarr_gateway_core::NativePolicy>,
    },
    /// Create signed links that open single files for anyone until they expire.
    ///
    /// Signs with the key from the config; no running server is needed. The
    /// gateway must run with the same config for the links to work.
    Link {
        /// Files to link.
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
        /// TOML config file with `dirs` and a `[links]` section.
        #[arg(long, short, env = "ZARR_GATEWAY_CONFIG")]
        config: PathBuf,
        /// Days the link stays valid; -1 for never [default: links.default_expiry].
        #[arg(long, allow_negative_numbers = true)]
        expires: Option<f64>,
        /// Base URL of the gateway [default: public_url from the config, else http://BIND].
        #[arg(long)]
        base_url: Option<String>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Make a caller token for service mode and the hash for the config.
    ///
    /// The token goes to the caller (e.g. into freva-rest's secrets) and is
    /// shown only here; the config gets only its hash, under
    /// `[callers.NAME]`. Add the new hash next to the old one to rotate,
    /// and remove the old one once the caller uses the new token.
    CallerToken {
        /// The caller's name, e.g. freva-ces.
        name: String,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Print the HTTP API as an OpenAPI 3.1 document (JSON).
    Openapi,
    /// Show how files map to Zarr arrays and chunks.
    Inspect {
        /// Files to inspect.
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
        /// Compressor when chunks are re-encoded for python clients.
        #[arg(long, value_name = "zlib|lz4|zstd", default_value = "lz4")]
        python_codec: zarr_gateway_core::Codec,
        /// Uncompressed data for python clients.
        #[arg(long, value_name = "compress|pass-through", default_value = "compress")]
        python_raw: zarr_gateway_core::RawPolicy,
        /// Compressed data for python clients.
        #[arg(
            long,
            value_name = "pass-through|reencode",
            default_value = "pass-through"
        )]
        python_native: zarr_gateway_core::NativePolicy,
    },
}

/// Allow as many open files as the system lets this process have (the hard
/// limit, at most 65536), as many servers do: a soft limit of 1024 is common
/// and too low for joining many files. Before anything opens a file, so
/// the caches size themselves from the raised limit.
fn raise_open_file_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit and setrlimit only read and write the struct passed.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return;
        }
        let wanted = limit.rlim_max.min(65_536);
        if limit.rlim_cur < wanted {
            limit.rlim_cur = wanted;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    logging::init(cli.verbose);
    raise_open_file_limit();
    let result = match cli.command {
        Command::Serve {
            dirs,
            config,
            public,
            bind,
            token,
            no_token,
            python_codec,
            python_raw,
            python_native,
        } => serve(
            dirs,
            config,
            public,
            ServeOptions {
                bind,
                token,
                no_token,
                python_codec,
                python_raw,
                python_native,
            },
        ),
        Command::Link {
            files,
            config,
            expires,
            base_url,
            json,
        } => link(&files, &config, expires, base_url, json),
        Command::CallerToken { name, json } => caller_token(&name, json),
        Command::Openapi => {
            println!("{}", zarr_gateway_server::openapi_json());
            Ok(())
        }
        Command::Inspect {
            files,
            json,
            python_codec,
            python_raw,
            python_native,
        } => inspect(
            &files,
            json,
            &zarr_gateway_core::EncodingOptions {
                python: python_codec,
                python_raw,
                python_native,
            },
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

const DEFAULT_BIND: &str = "127.0.0.1:8321";

/// Startup guardrails. Refusing to start beats a warning in a log nobody
/// reads.
fn check_guardrails(
    bind: &SocketAddr,
    token: &Option<String>,
    service: bool,
) -> anyhow::Result<()> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 && !service {
        anyhow::bail!(
            "refusing to run as root in local mode: it would serve whatever root can read. \
             Run it as a normal user, or as root only in service mode, where every file is \
             read as the user a caller names."
        );
    }
    if !service && token.is_none() && !bind.ip().is_loopback() {
        anyhow::bail!(
            "refusing to listen on {bind} without a token; drop --no-token or bind to 127.0.0.1"
        );
    }
    Ok(())
}

/// Options of `serve` that override the config file.
struct ServeOptions {
    bind: Option<SocketAddr>,
    token: Option<String>,
    no_token: bool,
    python_codec: Option<zarr_gateway_core::Codec>,
    python_raw: Option<zarr_gateway_core::RawPolicy>,
    python_native: Option<zarr_gateway_core::NativePolicy>,
}

fn serve(
    dirs: Vec<PathBuf>,
    config_path: Option<PathBuf>,
    public: Vec<PathBuf>,
    options: ServeOptions,
) -> anyhow::Result<()> {
    let ServeOptions {
        bind,
        token,
        no_token,
        python_codec,
        python_raw,
        python_native,
    } = options;
    let config = match &config_path {
        Some(path) => config::Config::load(path)?,
        None => config::Config::default(),
    };
    logging::from_config(config.log_level);
    tracing::info!(
        "open files: up to {}",
        zarr_gateway_formats::file::open_file_limit()
    );
    let bind = bind
        .or(config.bind)
        .unwrap_or_else(|| DEFAULT_BIND.parse().unwrap());
    let service = config.service_mode();
    anyhow::ensure!(
        !(service && (token.is_some() || no_token)),
        "--token and --no-token are for local mode; this config has callers (service mode)"
    );
    anyhow::ensure!(
        !(service && config.token.is_some()),
        "`token` and [callers] exclude each other: local mode has one token, \
         service mode has callers"
    );
    let callers = config.callers()?;
    let min_uid = config.min_uid;
    let allow_from = config.allow_from()?;
    anyhow::ensure!(
        !service || !allow_from.is_empty(),
        "service mode needs `allow_from`: the addresses of the proxies and services that \
         call the gateway (it never talks to users' clients)"
    );
    let tls = config.tls()?;
    // SAFETY: geteuid has no preconditions.
    let root = (unsafe { libc::geteuid() } == 0 && service).then(|| config.root_settings());
    anyhow::ensure!(
        root.is_some() || config.root.is_none(),
        "[root] is for a gateway started as root in service mode"
    );
    if service && tls.is_none() && !bind.ip().is_loopback() {
        tracing::warn!(
            "service mode on {bind} without TLS: caller tokens and links cross the network \
             in clear text; set [tls] unless a proxy on this host terminates it"
        );
    }
    let token = match (service, no_token, token.or(config.token.clone())) {
        (true, _, _) | (false, true, _) => None,
        (false, false, Some(t)) => Some(t),
        (false, false, None) => Some(config::random_hex(16)?),
    };
    check_guardrails(&bind, &token, service)?;
    let dirs = if dirs.is_empty() { config.dirs } else { dirs };
    anyhow::ensure!(
        !dirs.is_empty(),
        "no directory to serve: give DIR arguments or `dirs` in a --config file"
    );
    let roots = dirs
        .iter()
        .map(|d| zarr_gateway_server::Root::new(d))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let public = if public.is_empty() {
        config.public
    } else {
        public
    };
    let public = public
        .iter()
        .map(|d| zarr_gateway_server::Root::new(d))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let links = config.links.settings(service)?;
    let aggregates = config.aggregates.settings()?;
    let encoding = zarr_gateway_core::EncodingOptions {
        python: match python_codec {
            Some(codec) => codec,
            None => config.encoding.python()?,
        },
        python_raw: match python_raw {
            Some(policy) => policy,
            None => config.encoding.python_raw()?,
        },
        python_native: match python_native {
            Some(policy) => policy,
            None => config.encoding.python_native()?,
        },
    };
    // A thread the runtime starts from one reading as a user would keep that
    // user's identity: put every new thread back to the process's own.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .on_thread_start(zarr_gateway_server::fsid::reset_thread)
        .build()?;
    let served = runtime.block_on(async move {
        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .with_context(|| format!("cannot listen on {bind}"))?;
        let addr = listener.local_addr()?;
        // Before printing the URLs: whoever waits for them may stop us at once.
        let signals =
            zarr_gateway_server::signals().context("cannot install signal handlers")?;
        let host = if addr.ip().is_unspecified() {
            "127.0.0.1".to_string()
        } else {
            addr.ip().to_string()
        };
        let url_token = token
            .clone()
            .unwrap_or_else(|| zarr_gateway_server::NO_TOKEN.into());
        println!("zarr-gateway {}", env!("CARGO_PKG_VERSION"));
        for (i, root) in roots.iter().enumerate() {
            let label = if i == 0 { "Serving:" } else { "" };
            println!("{label:<9}{}", root.given.display());
        }
        for (i, prefix) in public.iter().enumerate() {
            let label = if i == 0 { "Public:" } else { "" };
            println!("{label:<9}{}", prefix.given.display());
        }
        if service {
            // Lifetimes are per caller; and which addresses may connect.
            let nets: Vec<String> = allow_from.iter().map(ToString::to_string).collect();
            println!("Allowed: {}", nets.join(", "));
            for name in callers.names() {
                let caller = callers.get(name).expect("listed callers exist");
                let shared = match caller.shared_links {
                    Some(s) => format!("shared {} (at most {})", s.default, s.max),
                    None => "no shared links".to_string(),
                };
                println!(
                    "Caller:  {name}: {}, links {} (at most {}), {shared}",
                    if caller.per_user { "per user" } else { "no users" },
                    caller.user_links.default,
                    caller.user_links.max,
                );
            }
        } else if links.allow_public {
            println!(
                "Links:   on, valid for {} by default, at most {}",
                links.default_expiry, links.max_expiry
            );
        }
        if let Some(dir) = &aggregates.dir {
            let kept = if aggregates.keep_unused == 0.0 {
                "kept".to_string()
            } else {
                format!("deleted after {} days unused", aggregates.keep_unused)
            };
            println!("Joins:   {} ({kept})", dir.display());
        }
        let scheme = if tls.is_some() { "https" } else { "http" };
        let base = format!("{scheme}://{host}:{}", addr.port());
        println!("Listening: {base}");
        if service {
            println!(
                "Mode:    service (data only through signed links){}",
                if root.is_some() {
                    ", reading files as each request's user"
                } else {
                    ""
                }
            );
        } else {
            println!("Portal:  {base}/?token={url_token}");
            println!(
                "Zarr:    {base}/z/{url_token}/{{python|browser}}/{{absolute path without extension}}.zarr"
            );
        }
        println!("API:     {base}/docs");
        use std::io::Write;
        std::io::stdout().flush()?;
        let config = zarr_gateway_server::Config {
            roots: roots.into_iter().map(|r| r.given).collect(),
            public: public.into_iter().map(|r| r.given).collect(),
            token,
            callers,
            min_uid: min_uid.unwrap_or(zarr_gateway_server::access::DEFAULT_MIN_UID),
            allow_from,
            tls,
            root,
            links,
            encoding,
            aggregates,
        };
        zarr_gateway_server::serve(config, listener, signals).await
    });
    // Builds and computations run on blocking threads and would otherwise
    // keep the process alive until they finish. A half-built aggregate is
    // never visible (written to a temporary name), so it is safe to leave.
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
    served
}

/// How long a stopping gateway waits for running builds.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

fn link(
    files: &[PathBuf],
    config_path: &Path,
    expires: Option<f64>,
    base_url: Option<String>,
    as_json: bool,
) -> anyhow::Result<()> {
    use zarr_gateway_server::links::{self, Claims, Expiry, LinkKey};

    let config = config::Config::load(config_path)?;
    anyhow::ensure!(
        !config.service_mode(),
        "{} has callers (service mode): there, links are made by callers through \
         POST /api/links, so that each names its user and is audited",
        config_path.display()
    );
    anyhow::ensure!(
        config.links.allow_public == Some(true),
        "links are off: set `allow_public = true` in the [links] section of {}",
        config_path.display()
    );
    let settings = config.links.settings(false)?;
    let key = LinkKey::new(settings.key.clone().expect("checked by settings()"))
        .map_err(anyhow::Error::msg)?;
    let expiry = match expires {
        Some(days) => Expiry::from_days(days).map_err(anyhow::Error::msg)?,
        None => settings.default_expiry,
    };
    anyhow::ensure!(
        expiry.within(settings.max_expiry),
        "--expires {expiry} is longer than links.max_expiry ({})",
        settings.max_expiry
    );
    let roots = config
        .dirs
        .iter()
        .map(|d| zarr_gateway_server::Root::new(d))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let base = base_url.or(config.public_url.clone()).unwrap_or_else(|| {
        format!(
            "http://{}",
            config
                .bind
                .map_or(DEFAULT_BIND.to_string(), |b| b.to_string())
        )
    });
    let base = base.trim_end_matches('/');

    let now = links::now();
    let mut made = Vec::new();
    for file in files {
        let full = file
            .canonicalize()
            .with_context(|| format!("cannot open {}", file.display()))?;
        anyhow::ensure!(
            zarr_gateway_formats::is_store_path(&full),
            "{} is not a file",
            file.display()
        );
        anyhow::ensure!(
            roots.iter().any(|r| full.starts_with(&r.canonical)),
            "{} is not under a directory in `dirs` of {}",
            file.display(),
            config_path.display()
        );
        zarr_gateway_formats::open(&full).with_context(|| format!("{}", file.display()))?;
        let claims = Claims::new(&full, now, expiry);
        let link = key.sign(&claims);
        let (browser, python) = zarr_gateway_server::link_urls(&link, &full);
        made.push(serde_json::json!({
            "file": full.to_string_lossy(),
            "browser": format!("{base}{browser}"),
            "python": format!("{base}{python}"),
            "expires_at": claims.e,
        }));
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&made)?);
        return Ok(());
    }
    for m in &made {
        let until = match m["expires_at"].as_i64() {
            Some(e) => chrono::DateTime::from_timestamp(e, 0)
                .map(|t| format!("valid until {}", t.format("%Y-%m-%d %H:%M UTC")))
                .unwrap_or_default(),
            None => "never expires".into(),
        };
        println!("{} ({until})", m["file"].as_str().unwrap_or_default());
        println!("  browser: {}", m["browser"].as_str().unwrap_or_default());
        println!("  python:  {}", m["python"].as_str().unwrap_or_default());
    }
    Ok(())
}

fn caller_token(name: &str, as_json: bool) -> anyhow::Result<()> {
    use zarr_gateway_server::callers;
    anyhow::ensure!(
        callers::valid_name(name),
        "caller name {name:?}: use letters, digits, '-', '_' and '.' (at most 64)"
    );
    let random = config::random_bytes(32)?;
    let (token, hash) = callers::new_token(&random).map_err(anyhow::Error::msg)?;
    if as_json {
        let out = serde_json::json!({"caller": name, "token": token, "hash": hash});
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    println!("Token for the caller (shown only now; keep it secret):");
    println!();
    println!("  {token}");
    println!();
    println!("For the gateway's config:");
    println!();
    println!("  [callers.{name}]");
    println!("  hashes = [\"{hash}\"]");
    println!();
    println!(
        "The caller sends it as `Authorization: Bearer {}...`.",
        callers::TOKEN_PREFIX
    );
    Ok(())
}

fn inspect(
    files: &[PathBuf],
    as_json: bool,
    encoding: &zarr_gateway_core::EncodingOptions,
) -> anyhow::Result<()> {
    let mut reports = Vec::new();
    let mut failed = false;
    for path in files {
        match zarr_gateway_formats::open(path) {
            Ok(dataset) => {
                if as_json {
                    let mut v = zarr_gateway_server::describe(&dataset, encoding);
                    v["file"] = serde_json::Value::from(path.to_string_lossy());
                    reports.push(v);
                } else {
                    print_table(path, &dataset, encoding);
                }
            }
            Err(e) => {
                failed = true;
                if as_json {
                    reports.push(serde_json::json!({
                        "file": path.to_string_lossy(),
                        "error": e.to_string(),
                    }));
                } else {
                    eprintln!("{}: {e}", path.display());
                }
            }
        }
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    }
    if failed {
        anyhow::bail!("some files could not be opened");
    }
    Ok(())
}

fn print_table(
    path: &std::path::Path,
    dataset: &zarr_gateway_core::Dataset,
    encoding: &zarr_gateway_core::EncodingOptions,
) {
    let dims = |v: &[u64]| {
        if v.is_empty() {
            "scalar".to_string()
        } else {
            v.iter().map(u64::to_string).collect::<Vec<_>>().join("x")
        }
    };
    println!("{}  ({})", path.display(), dataset.format);
    let mut rows = vec![[
        "array".to_string(),
        "dims".to_string(),
        "shape".to_string(),
        "chunks".to_string(),
        "dtype".to_string(),
        "stored as".to_string(),
        "python".to_string(),
        "browser".to_string(),
    ]];
    for a in dataset.arrays.values() {
        let served = |p: Profile| {
            let plan = p.plan(a, encoding);
            match plan.mode {
                zarr_gateway_core::Mode::PassThrough => "pass-through".to_string(),
                zarr_gateway_core::Mode::Compress => {
                    format!("compress to {}", plan.encoding.describe())
                }
                zarr_gateway_core::Mode::Transcode => {
                    format!("transcode to {}", plan.encoding.describe())
                }
            }
        };
        rows.push([
            a.name.clone(),
            a.dims.join(","),
            dims(&a.shape),
            dims(&a.chunks),
            a.dtype.zarr_v2(),
            a.source
                .native_encoding()
                .map(|e| e.describe())
                .unwrap_or_else(|| "needs decoding".into()),
            served(Profile::Python),
            served(Profile::Browser),
        ]);
    }
    let widths: Vec<usize> = (0..8)
        .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    for row in &rows {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell:<w$}"))
            .collect();
        println!("  {}", line.join("  ").trim_end());
    }
    for w in &dataset.warnings {
        println!("  warning: {w}");
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from(["zarr-gateway", "serve", "-vv", "/data"]).unwrap();
        assert_eq!(cli.verbose, 2);
        let cli = Cli::try_parse_from(["zarr-gateway", "-v", "serve", "/data"]).unwrap();
        assert_eq!(cli.verbose, 1);
    }

    #[test]
    fn short_options() {
        let cli = Cli::try_parse_from([
            "zarr-gateway",
            "serve",
            "/a",
            "/b",
            "-p",
            "/a/pub",
            "-p",
            "/b/pub",
            "-b",
            "127.0.0.1:9000",
            "-t",
            "secret",
            "-c",
            "gw.toml",
        ])
        .unwrap();
        let Command::Serve {
            dirs,
            config,
            public,
            bind,
            token,
            no_token,
            python_codec,
            python_raw,
            python_native,
        } = cli.command
        else {
            panic!("not serve");
        };
        assert_eq!(python_codec, None);
        assert_eq!(python_raw, None);
        assert_eq!(python_native, None);
        assert_eq!(dirs, [PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(public, [PathBuf::from("/a/pub"), PathBuf::from("/b/pub")]);
        assert_eq!(bind.unwrap().port(), 9000);
        assert_eq!(token.as_deref(), Some("secret"));
        assert_eq!(config, Some(PathBuf::from("gw.toml")));
        assert!(!no_token);
        assert!(
            Cli::try_parse_from(["zarr-gateway", "serve", "/a", "-t", "x", "--no-token"]).is_err()
        );
        let cli =
            Cli::try_parse_from(["zarr-gateway", "serve", "/a", "--python-codec", "zstd"]).unwrap();
        let Command::Serve { python_codec, .. } = cli.command else {
            panic!("not serve");
        };
        assert_eq!(python_codec, Some(zarr_gateway_core::Codec::Zstd));
        assert!(
            Cli::try_parse_from(["zarr-gateway", "serve", "/a", "--python-codec", "gzip"]).is_err()
        );
    }
}
