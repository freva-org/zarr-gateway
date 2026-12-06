//! The TOML config file read by `zarr-gateway serve --config` and
//! `zarr-gateway link`.
//!
//! ```toml
//! bind  = "127.0.0.1:8321"
//! token = "change-me"
//! dirs   = ["/work/bb1234", "/pool/data/ERA5"]
//! public = ["/pool/data/ERA5"]
//! public_url = "https://gateway.example.org"
//! log_level  = "warn"     # error, warn, info or debug; -v / -vv override it
//!
//! [links]
//! allow_public   = true
//! default_expiry = 7      # days; -1 = never
//! max_expiry     = -1
//! key_file       = "~/.config/zarr-gateway/link.key"   # or: key = "..."
//!
//! [aggregates]
//! dir         = "/var/lib/zarr-gateway/aggregates"   # turns them on
//! keep_unused = 30      # days until an unused one is deleted; 0 = keep
//! max_files   = 10000   # per request
//! builds      = 2       # built at the same time
//! reads       = 8       # files one build reads at the same time
//! ```
//!
//! Relative paths are relative to the config file, `~/` is the home
//! directory. A file that holds a secret (`token`, `links.key`, or the key
//! file itself) must not be readable by other users.
//!
//! String values may use environment variables: `${NAME}`, or
//! `${NAME:-default}` when the variable is unset or empty; `$$` is a literal
//! `$`. Expansion happens after the TOML is parsed, value by value, so a
//! variable cannot add settings. An unset variable without a default is an
//! error. A `token` or `key` that only refers to variables (`"${ZG_TOKEN}"`)
//! keeps the secret out of the file, which then may be readable by others.

use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Deserializer};
use zarr_gateway_server::links::{Expiry, MIN_KEY_BYTES};
use zarr_gateway_server::{AggregateSettings, LinkSettings};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Address to listen on.
    pub bind: Option<SocketAddr>,
    /// Access token for single-user mode.
    pub token: Option<String>,
    /// Directories whose files may be served.
    #[serde(default)]
    pub dirs: Vec<PathBuf>,
    /// Prefixes anyone may read without a token.
    #[serde(default)]
    pub public: Vec<PathBuf>,
    /// Base URL that `zarr-gateway link` prints links with, e.g. the
    /// address of a reverse proxy in front of the gateway.
    pub public_url: Option<String>,
    /// How much to log: error, warn (default), info or debug. `-v`/`-vv`
    /// and `ZARR_GATEWAY_LOG` take precedence.
    pub log_level: Option<crate::logging::LogLevel>,
    #[serde(default)]
    pub links: Links,
    #[serde(default)]
    pub encoding: EncodingSection,
    #[serde(default)]
    pub aggregates: AggregatesSection,
}

/// `[aggregates]`: joining many files into one store.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AggregatesSection {
    /// Where built aggregates are stored; setting it turns aggregates on.
    pub dir: Option<PathBuf>,
    /// Days an aggregate may go unused before it is deleted; 0 keeps them.
    pub keep_unused: Days,
    /// Most files per request, after expanding patterns.
    pub max_files: usize,
    /// Aggregates built at the same time; more wait in line.
    pub builds: usize,
    /// Files one build reads at the same time.
    pub reads: usize,
    /// Most data one computation may read, GB uncompressed; 0: no limit.
    pub compute_max_gb: Days,
}

impl Default for AggregatesSection {
    fn default() -> Self {
        let d = AggregateSettings::default();
        Self {
            dir: d.dir,
            keep_unused: Days(d.keep_unused),
            max_files: d.max_files,
            builds: d.builds,
            reads: d.reads,
            compute_max_gb: Days(d.compute_max_gb),
        }
    }
}

impl AggregatesSection {
    pub fn settings(&self) -> anyhow::Result<AggregateSettings> {
        let settings = AggregateSettings {
            dir: self.dir.clone(),
            keep_unused: self.keep_unused.0,
            max_files: self.max_files,
            builds: self.builds,
            reads: self.reads,
            compute_max_gb: self.compute_max_gb.0,
        };
        settings.validate()?;
        Ok(settings)
    }
}

/// `[encoding]`: how chunks are encoded when they cannot be passed through.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodingSection {
    /// Compressor for python clients: "zlib", "lz4" (default) or "zstd".
    pub python: Option<String>,
    /// Uncompressed data for python clients: "compress" (default) or "pass-through".
    pub python_raw: Option<String>,
    /// Compressed data for python clients: "pass-through" (default) or "reencode".
    pub python_native: Option<String>,
}

impl EncodingSection {
    pub fn python_native(&self) -> anyhow::Result<zarr_gateway_core::NativePolicy> {
        match &self.python_native {
            None => Ok(zarr_gateway_core::NativePolicy::default()),
            Some(name) => name
                .parse()
                .map_err(|e| anyhow::anyhow!("encoding.python_native: {e}")),
        }
    }

    pub fn python_raw(&self) -> anyhow::Result<zarr_gateway_core::RawPolicy> {
        match &self.python_raw {
            None => Ok(zarr_gateway_core::RawPolicy::default()),
            Some(name) => name
                .parse()
                .map_err(|e| anyhow::anyhow!("encoding.python_raw: {e}")),
        }
    }

    pub fn python(&self) -> anyhow::Result<zarr_gateway_core::Codec> {
        match &self.python {
            None => Ok(zarr_gateway_core::Codec::default()),
            Some(name) => name
                .parse()
                .map_err(|e| anyhow::anyhow!("encoding.python: {e}")),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Links {
    /// Whether the token holder may create signed links.
    pub allow_public: bool,
    /// Days; -1 for never.
    pub default_expiry: Days,
    /// Days; -1 for never.
    pub max_expiry: Days,
    /// The signing key itself, at least 32 characters.
    pub key: Option<String>,
    /// A file holding the signing key; created if missing.
    pub key_file: Option<PathBuf>,
}

impl Default for Links {
    fn default() -> Self {
        Self {
            allow_public: false,
            default_expiry: Days(7.0),
            max_expiry: Days(30.0),
            key: None,
            key_file: None,
        }
    }
}

/// A number (of days, of GB), written as an integer, a float or a string.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Days(pub f64);

impl<'de> Deserialize<'de> for Days {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // A string is accepted too, for values like "${ZG_MAX_EXPIRY:--1}".
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Number {
            Int(i64),
            Float(f64),
            Text(String),
        }
        Ok(Days(match Number::deserialize(d)? {
            Number::Int(i) => i as f64,
            Number::Float(f) => f,
            Number::Text(t) => t
                .trim()
                .parse()
                .map_err(|_| serde::de::Error::custom(format!("expected a number, got {t:?}")))?,
        }))
    }
}

impl Config {
    /// Read `path`, expand environment variables, resolve the paths in it
    /// and check its permissions.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        Self::load_with(path, &|name| std::env::var(name).ok())
    }

    fn load_with(path: &Path, env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let mut table: toml::Table =
            toml::from_str(&text).with_context(|| format!("in {}", path.display()))?;
        // Judge secrets on the text as written, before variables are filled in.
        let literal = |v: Option<&toml::Value>| {
            v.and_then(toml::Value::as_str)
                .is_some_and(|s| !only_variables(s))
        };
        let links = table.get("links").and_then(toml::Value::as_table);
        if literal(table.get("token")) || literal(links.and_then(|l| l.get("key"))) {
            check_private(path)?;
        }
        for (key, value) in table.iter_mut() {
            expand_value(value, key, env).with_context(|| format!("in {}", path.display()))?;
        }
        let mut config: Config = toml::Value::Table(table)
            .try_into()
            .with_context(|| format!("in {}", path.display()))?;
        let base = std::path::absolute(path)?
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"));
        let expand_all = |paths: &[PathBuf]| paths.iter().map(|p| expand(p, &base)).collect();
        config.dirs = expand_all(&config.dirs);
        config.public = expand_all(&config.public);
        config.links.key_file = config.links.key_file.as_deref().map(|p| expand(p, &base));
        config.aggregates.dir = config.aggregates.dir.as_deref().map(|p| expand(p, &base));
        Ok(config)
    }
}

impl Links {
    /// Settings for the server. The key is loaded (or created) when links
    /// are on.
    pub fn settings(&self) -> anyhow::Result<LinkSettings> {
        let days = |d: Days, name: &str| {
            Expiry::from_days(d.0).map_err(|e| anyhow::anyhow!("links.{name}: {e}"))
        };
        let settings = LinkSettings {
            allow_public: self.allow_public,
            default_expiry: days(self.default_expiry, "default_expiry")?,
            max_expiry: days(self.max_expiry, "max_expiry")?,
            key: if self.allow_public {
                Some(self.key_bytes()?)
            } else {
                None
            },
        };
        settings.validate()?;
        Ok(settings)
    }

    fn key_bytes(&self) -> anyhow::Result<Vec<u8>> {
        match (&self.key, &self.key_file) {
            (Some(_), Some(_)) => bail!("set either links.key or links.key_file, not both"),
            (Some(key), None) => {
                ensure!(
                    key.len() >= MIN_KEY_BYTES,
                    "links.key must be at least {MIN_KEY_BYTES} characters long"
                );
                Ok(key.as_bytes().to_vec())
            }
            (None, file) => read_or_create_key(&file.clone().unwrap_or_else(default_key_file)),
        }
    }
}

/// `$XDG_CONFIG_HOME/zarr-gateway/link.key`, by default under `~/.config`.
pub fn default_key_file() -> PathBuf {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    config_home.join("zarr-gateway").join("link.key")
}

fn read_or_create_key(path: &Path) -> anyhow::Result<Vec<u8>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            check_private(path)?;
            let key = text.trim();
            ensure!(
                key.len() >= MIN_KEY_BYTES,
                "the key in {} must be at least {MIN_KEY_BYTES} characters long",
                path.display()
            );
            Ok(key.as_bytes().to_vec())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .with_context(|| format!("cannot create {}", dir.display()))?;
            }
            let key = random_hex(32)?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .with_context(|| format!("cannot create {}", path.display()))?;
            writeln!(file, "{key}")?;
            eprintln!("Created a new link key in {}", path.display());
            Ok(key.into_bytes())
        }
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Refuse files with secrets that other users can read or change, as ssh
/// does for private keys.
fn check_private(path: &Path) -> anyhow::Result<()> {
    let mode = std::fs::metadata(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .permissions()
        .mode();
    ensure!(
        mode & 0o077 == 0,
        "{} holds a secret but other users can access it (mode {:o}); run `chmod 600 {}`",
        path.display(),
        mode & 0o777,
        path.display()
    );
    Ok(())
}

/// Expand environment variables in every string under `value`; `key` names
/// the setting for error messages.
fn expand_value(
    value: &mut toml::Value,
    key: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> anyhow::Result<()> {
    match value {
        toml::Value::String(s) => {
            *s = expand_vars(s, env).map_err(|e| anyhow::anyhow!("{key}: {e}"))?;
        }
        toml::Value::Array(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                expand_value(item, &format!("{key}[{i}]"), env)?;
            }
        }
        toml::Value::Table(table) => {
            for (k, item) in table.iter_mut() {
                expand_value(item, &format!("{key}.{k}"), env)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Expand `${NAME}`, `${NAME:-default}` and `$$` in `s`. A variable that is
/// set and not empty is used as it is, without expanding it again; a
/// default may itself contain variables. Any other `$` stays as it is.
fn expand_vars(s: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        if let Some(tail) = after.strip_prefix('$') {
            out.push('$');
            rest = tail;
        } else if let Some(body_and_tail) = after.strip_prefix('{') {
            let end =
                closing_brace(body_and_tail).ok_or_else(|| format!("unterminated ${{ in {s:?}"))?;
            let body = &body_and_tail[..end];
            let (name, default) = match body.split_once(":-") {
                Some((name, default)) => (name, Some(default)),
                None => (body, None),
            };
            if !valid_name(name) {
                return Err(format!("invalid variable name {name:?} in {s:?}"));
            }
            match (env(name).filter(|v| !v.is_empty()), default) {
                (Some(value), _) => out.push_str(&value),
                (None, Some(default)) => out.push_str(&expand_vars(default, env)?),
                (None, None) => {
                    return Err(format!(
                        "environment variable {name} is not set (or empty); \
                         set it or write ${{{name}:-default}}"
                    ));
                }
            }
            rest = &body_and_tail[end + 1..];
        } else {
            out.push('$');
            rest = after;
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// Index of the `}` closing a `${`, counting nested `${...}` in defaults.
fn closing_brace(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                depth += 1;
                i += 1;
            }
            b'}' if depth == 0 => return Some(i),
            b'}' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    None
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether `s` consists only of `${NAME}` references, so that it holds no
/// secret itself. A default (`${NAME:-...}`) counts as written out.
fn only_variables(s: &str) -> bool {
    let mut rest = s;
    while !rest.is_empty() {
        let Some(body) = rest.strip_prefix("${") else {
            return false;
        };
        let Some(end) = body.find('}') else {
            return false;
        };
        if !valid_name(&body[..end]) {
            return false;
        }
        rest = &body[end + 1..];
    }
    true
}

/// `~/x` is relative to the home directory, other relative paths to `base`.
fn expand(path: &Path, base: &Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => base.join(path),
    }
}

/// `bytes` random bytes from the kernel's CSPRNG, hex-encoded.
pub fn random_hex(bytes: usize) -> anyhow::Result<String> {
    use std::io::Read;
    let mut buf = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .context("reading /dev/urandom")?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, text: &str, mode: u32) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn full_example_with_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "gw.toml",
            r#"
            bind = "127.0.0.1:9000"
            token = "secret"
            dirs = ["data", "/abs"]
            public = ["data/pub"]
            [links]
            allow_public = true
            default_expiry = 0.5
            max_expiry = -1
            key = "0123456789abcdef0123456789abcdef"
            "#,
            0o600,
        );
        let config = Config::load(&path).unwrap();
        assert_eq!(config.log_level, None);
        assert_eq!(config.bind.unwrap().port(), 9000);
        let level = write(dir.path(), "l.toml", "log_level = \"DEBUG\"\n", 0o600);
        assert_eq!(
            Config::load(&level).unwrap().log_level,
            Some(crate::logging::LogLevel::Debug)
        );
        let wrong = write(dir.path(), "w.toml", "log_level = \"trace\"\n", 0o600);
        let err = format!("{:#}", Config::load(&wrong).unwrap_err());
        assert!(err.contains("error, warn, info or debug"), "{err}");
        assert_eq!(
            config.dirs,
            [dir.path().join("data"), PathBuf::from("/abs")]
        );
        assert_eq!(config.public, [dir.path().join("data/pub")]);
        let s = config.links.settings().unwrap();
        assert_eq!(s.default_expiry, Expiry::Days(0.5));
        assert_eq!(s.max_expiry, Expiry::Never);
        assert_eq!(s.key.unwrap().len(), 32);
    }

    #[test]
    fn secrets_need_private_files() {
        let dir = tempfile::tempdir().unwrap();
        let open = write(dir.path(), "a.toml", "token = \"x\"\n", 0o644);
        let err = Config::load(&open).unwrap_err().to_string();
        assert!(err.contains("chmod 600"), "{err}");
        // Without a secret, a readable file is fine.
        let plain = write(dir.path(), "b.toml", "dirs = [\"/x\"]\n", 0o644);
        assert!(Config::load(&plain).is_ok());
        assert!(Config::load(&write(dir.path(), "c.toml", "tokn = 1\n", 0o600)).is_err());
    }

    #[test]
    fn key_or_key_file() {
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("keys/link.key");
        let links = |key: Option<&str>, file: Option<&Path>| Links {
            allow_public: true,
            key: key.map(str::to_string),
            key_file: file.map(Path::to_path_buf),
            ..Links::default()
        };
        let both = links(Some(&"k".repeat(32)), Some(&key_file)).settings();
        assert!(both.unwrap_err().to_string().contains("not both"));
        assert!(links(Some("short"), None).settings().is_err());

        // A missing key file is created, private, and read back the same.
        let first = links(None, Some(&key_file))
            .settings()
            .unwrap()
            .key
            .unwrap();
        let mode = std::fs::metadata(&key_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let again = links(None, Some(&key_file))
            .settings()
            .unwrap()
            .key
            .unwrap();
        assert_eq!(first, again);
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(links(None, Some(&key_file)).settings().is_err());
    }

    fn env(name: &str) -> Option<String> {
        match name {
            "HOME" => Some("/home/me".into()),
            "PROJECT" => Some("bb1234".into()),
            "EMPTY" => Some(String::new()),
            "TOKEN" => Some("s3cret-from-env".into()),
            "TRICKY" => Some("${HOME}\"\nallow_public = true".into()),
            _ => None,
        }
    }

    #[test]
    fn variables_are_expanded() {
        let x = |s: &str| expand_vars(s, &env);
        assert_eq!(x("/work/${PROJECT}/out").unwrap(), "/work/bb1234/out");
        assert_eq!(x("${UNSET:-/tmp}/a").unwrap(), "/tmp/a");
        assert_eq!(x("${EMPTY:-fallback}").unwrap(), "fallback");
        assert_eq!(x("${UNSET:-${HOME}/.config}").unwrap(), "/home/me/.config");
        assert_eq!(x("${UNSET:-}").unwrap(), "");
        assert_eq!(
            x("cost: $$5, plain $x stays").unwrap(),
            "cost: $5, plain $x stays"
        );
        // Values are not expanded again.
        assert_eq!(x("${TRICKY}").unwrap(), "${HOME}\"\nallow_public = true");
        assert!(x("${UNSET}").unwrap_err().contains("UNSET is not set"));
        assert!(x("${EMPTY}").is_err());
        assert!(x("${PROJECT").unwrap_err().contains("unterminated"));
        assert!(
            x("${9LIVES}")
                .unwrap_err()
                .contains("invalid variable name")
        );
    }

    #[test]
    fn only_variable_references_hold_no_secret() {
        assert!(only_variables("${TOKEN}"));
        assert!(only_variables("${A}${B}"));
        assert!(!only_variables("${TOKEN:-literal}"));
        assert!(!only_variables("abc${TOKEN}"));
        assert!(!only_variables("plain"));
    }

    #[test]
    fn config_with_variables() {
        let dir = tempfile::tempdir().unwrap();
        // Readable by others: fine, because the token comes from the environment.
        let path = write(
            dir.path(),
            "gw.toml",
            r#"
            token = "${TOKEN}"
            dirs = ["/work/${PROJECT}", "${UNSET:-data}"]
            [links]
            max_expiry = "${UNSET:--1}"
            default_expiry = "${UNSET:-2.5}"
            key_file = "${HOME}/.config/zarr-gateway/link.key"
            "#,
            0o644,
        );
        let config = Config::load_with(&path, &env).unwrap();
        assert_eq!(config.token.as_deref(), Some("s3cret-from-env"));
        assert_eq!(
            config.dirs,
            [PathBuf::from("/work/bb1234"), dir.path().join("data")]
        );
        assert_eq!(config.links.max_expiry, Days(-1.0));
        assert_eq!(config.links.default_expiry, Days(2.5));
        assert_eq!(
            config.links.key_file.unwrap(),
            PathBuf::from("/home/me/.config/zarr-gateway/link.key")
        );

        // A default written in the file is a literal secret again.
        let open = write(dir.path(), "b.toml", "token = \"${UNSET:-x}\"\n", 0o644);
        assert!(
            Config::load_with(&open, &env)
                .unwrap_err()
                .to_string()
                .contains("chmod 600")
        );

        let missing = write(dir.path(), "c.toml", "dirs = [\"${NOPE}/x\"]\n", 0o644);
        let err = format!("{:#}", Config::load_with(&missing, &env).unwrap_err());
        assert!(
            err.contains("dirs[0]") && err.contains("NOPE is not set"),
            "{err}"
        );
    }

    #[test]
    fn encoding_section() {
        let dir = tempfile::tempdir().unwrap();
        let ok = write(
            dir.path(),
            "a.toml",
            "[encoding]\npython = \"zstd\"\n",
            0o644,
        );
        let python = Config::load(&ok).unwrap().encoding.python().unwrap();
        assert_eq!(python, zarr_gateway_core::Codec::Zstd);
        let default = write(dir.path(), "b.toml", "dirs = [\"/x\"]\n", 0o644);
        let python = Config::load(&default).unwrap().encoding.python().unwrap();
        assert_eq!(python, zarr_gateway_core::Codec::Lz4);
        let policy = Config::load(&default)
            .unwrap()
            .encoding
            .python_raw()
            .unwrap();
        assert_eq!(policy, zarr_gateway_core::RawPolicy::Compress);
        let raw = write(
            dir.path(),
            "r.toml",
            "[encoding]\npython_raw = \"pass-through\"\n",
            0o644,
        );
        let policy = Config::load(&raw).unwrap().encoding.python_raw().unwrap();
        assert_eq!(policy, zarr_gateway_core::RawPolicy::PassThrough);
        let wrong = write(
            dir.path(),
            "w.toml",
            "[encoding]\npython_raw = \"zip\"\n",
            0o644,
        );
        assert!(Config::load(&wrong).unwrap().encoding.python_raw().is_err());
        let native = write(
            dir.path(),
            "n.toml",
            "[encoding]\npython_native = \"reencode\"\n",
            0o644,
        );
        let policy = Config::load(&native)
            .unwrap()
            .encoding
            .python_native()
            .unwrap();
        assert_eq!(policy, zarr_gateway_core::NativePolicy::Reencode);
        let policy = Config::load(&default)
            .unwrap()
            .encoding
            .python_native()
            .unwrap();
        assert_eq!(policy, zarr_gateway_core::NativePolicy::PassThrough);
        let bad = write(
            dir.path(),
            "c.toml",
            "[encoding]\npython = \"gzip\"\n",
            0o644,
        );
        let err = Config::load(&bad)
            .unwrap()
            .encoding
            .python()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("encoding.python") && err.contains("zlib, lz4 or zstd"),
            "{err}"
        );
    }

    #[test]
    fn expiries_are_checked() {
        let links = |default: f64, max: f64| Links {
            default_expiry: Days(default),
            max_expiry: Days(max),
            ..Links::default()
        };
        assert!(links(7.0, 30.0).settings().is_ok());
        assert!(links(-1.0, -1.0).settings().is_ok());
        assert!(links(-1.0, 30.0).settings().is_err());
        assert!(links(40.0, 30.0).settings().is_err());
        assert!(links(0.0, 30.0).settings().is_err());
        // Links off: no key needed or created.
        assert!(links(7.0, 30.0).settings().unwrap().key.is_none());
    }
}
