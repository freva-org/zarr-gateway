# zarr-gateway

Serve netCDF, HDF5 and GRIB files as Zarr, on demand, without converting
them and without precomputed reference files. Existing kerchunk references
(JSON or Parquet) are served the same way.

A Zarr client (xarray, zarr-python, gridlook, …) asks for metadata and
chunks; the gateway answers by reading the original file: chunk bytes are
passed through untouched when the file's compression has a Zarr equivalent,
and decoded and re-encoded otherwise. Serving a file copies nothing and
needs nothing indexed in advance. Many files can be joined into one store,
and means over time and area computed next to the data; those keep a small
document (and the means their values) in a directory of their own.

```console
$ zarr-gateway serve ~/data /work/bb1234
zarr-gateway 0.1.0
Serving: /home/me/data
         /work/bb1234
Listening: http://127.0.0.1:8321
Portal:  http://127.0.0.1:8321/?token=3f9c0e…
Zarr:    http://127.0.0.1:8321/z/3f9c0e…/{python|browser}/{absolute path without extension}.zarr
API:     http://127.0.0.1:8321/docs
```

Any file under the listed directories is a Zarr store at its absolute path
with its extension replaced by `.zarr` (`run1/tas.nc` → `run1/tas.zarr`).
Paste that URL into gridlook, or open it in xarray:

```python
import xarray as xr
ds = xr.open_zarr("http://127.0.0.1:8321/z/<token>/python/home/me/data/run1/tas.zarr",
                  consolidated=True, zarr_format=2)
```

The portal does the same for a path you type in and shows the variables.

## Status

Docs, with the systemd units and reverse proxy configs for every setup:
<https://zarr-gateway.readthedocs.io/en/latest/>

Two modes. **Local mode**: one user, one token, any number of served
directories. **Service mode**: the gateway answers named services (Freva
instances) with caller tokens, checks the file permissions of the users
they name, and serves data only through signed links behind a proxy; see
[Service mode](#service-mode).

| Format | Supported | Served as |
| --- | --- | --- |
| netCDF4 / HDF5 | chunked (deflate, shuffle, fletcher32), contiguous, compact layouts; root group; numeric and `char` types; unlimited dimensions; unwritten chunks | chunks passed through or transcoded |
| netCDF3 | classic, 64-bit offset, CDF-5; record and fixed variables | raw byte ranges, split into chunks |
| GRIB2 | product templates 4.0, 4.1, 4.8, 4.11; simple, complex, CCSDS, JPEG2000, PNG, run-length packing; bitmaps; regular lat/lon, regular and reduced Gaussian grids | decoded per message, with a decode cache |
| kerchunk references | JSON (versions 0 and 1, templates, inline data) and Parquet directories; codecs zlib, LZ4, zstd, shuffle, and GRIB2 messages (`grib`, `gribscan.rawgrib`); local files only | chunks passed through or transcoded, GRIB decoded; see [kerchunk references](#kerchunk-references) |
| Aggregates | many netCDF3/netCDF4/HDF5 files joined along time (or another dimension), variables in separate files merged; strict checks with problems reported per file; see [Aggregates](#aggregates) | chunks passed through where they line up with a file's, assembled from decoded pieces elsewhere |
| Computed means | of a joined store or any file: over time (whole range, per year, season, month or day, or all years together) and over area (weighted by cell area); see [Computed means](#computed-means) | stored values, compressed on the way out |
| Zarr v2 output | `.zmetadata`, `.zgroup`, `.zattrs`, `.zarray`, chunk keys | for both client profiles |

Not yet: data in S3 (see the roadmap), GRIB files and kerchunk references
as inputs of aggregates, statistics other than the mean, netCDF4 groups and
string variables, GRIB1, Zarr v3 output.

## How it works

**Two steps, as late as possible.** Opening a file reads only its metadata
(netCDF/HDF5 headers, GRIB section headers). An HDF5 chunk index is read on
the first chunk request for that variable. Descriptions are cached and
revalidated against the file's device, inode, size and mtime at most every
5 seconds, so a file that changes is picked up again.

**HDF5 is used for metadata only.** Chunk bytes are read with `pread` and
decoded in Rust, so chunk reads run in parallel and never take libhdf5's
global lock. GRIB values are decoded by the pure-Rust
[`grib`](https://crates.io/crates/grib) crate.

**Client profiles.** Each URL carries a profile:

- `python`: zarr-python and xarray understand shuffle and big-endian data, so
  everything with a Zarr equivalent is passed through untouched (HDF5
  shuffle+deflate becomes `filters: [shuffle]`, `compressor: zlib`; netCDF3
  keeps its big-endian byte order). Everything else, such as GRIB, is
  re-encoded as shuffle + LZ4, which numcodecs decodes several times faster
  than zlib. `[encoding] python = "zlib" | "lz4" | "zstd"` in the config, or
  `--python-codec`, picks the codec; zstd gives somewhat smaller chunks.
  Data stored uncompressed (netCDF3, contiguous HDF5) is shuffled and
  compressed with the same codec on the way out, typically 2-10x fewer
  bytes; `python_raw = "pass-through"` (or `--python-raw pass-through`)
  sends it as stored instead, which is faster on loopback and on HPC
  networks above a few Gbit/s.
  Data the file stores compressed (zlib, shuffle) passes through as
  stored; `python_native = "reencode"` (or `--python-native reencode`)
  decompresses it on the server and sends it with the python codec
  instead. The client then decompresses LZ4 rather than zlib, often the
  largest client-side cost for big netCDF4 files, at the price of server
  CPU, so it pays off on servers with cores to spare.
- `browser`: zlib only, little-endian, and raw data compressed, because
  browsers are usually bandwidth-bound and zlib is what every browser Zarr
  reader supports.

`zarr-gateway inspect FILE` shows, for every array, how it is stored and
whether each profile passes it through or transcodes it.

**Chunking of unchunked data.** Contiguous HDF5 datasets and netCDF3
variables have no chunks of their own. The gateway splits them along the
first dimension only, so every chunk is one byte range (or one record):
one row per chunk when rows are at least 64 KiB (typically one field per time
step), otherwise as many rows as fit in about 4 MiB.

**Fill values.** A variable's `_FillValue` becomes the Zarr `fill_value` and
unwritten chunks are answered with 404 (clients fill them). Without a
`_FillValue`, no fill value is advertised, as netCDF readers do, and
unwritten chunks are served filled with HDF5's fill value. Either way the
values match what netCDF readers return.

**GRIB arrays.** Fields are grouped into variables by discipline, parameter
category and number, level type, grid and product template. Ensemble member,
valid time and level become dimensions when they take more than one value
(single values become `GRIB_*` attributes). Reduced Gaussian grids are
served on a `values` dimension with computed `latitude`/`longitude`.
Spatial chunks hold up to 2²¹ points (8 MiB of float32); several chunks cut
from one message share a single decode through the cache.

## URLs

```text
GET /?token=…                          portal: path in, Zarr URLs out
GET /z/{token}/{profile}/{path}.zarr/{key}
                                       Zarr v2 keys of the file /{path}.nc (or .grib2, .h5, ...)
GET /s/{link}/{profile}/{name}.zarr/{key}
                                       the same through a signed link, no token
POST /api/links?token=…                create a signed link
POST /api/aggregates?token=…           join files into one store (see Aggregates)
GET /api/aggregates/{id}?token=…       how joining is going
POST /api/patterns?token=…             what files and patterns match, before joining
POST /api/computed?token=…             means over time or area (see Computed means)
GET /api/computed/{id}?token=…         how computing is going
GET /api/computed/offer?token=…&path=… what a file (or aggregate=ID) offers for that
GET /a/{token}/{profile}/{id}.zarr/{key}
                                       Zarr v2 keys of a joined or computed store
GET /healthz
GET /openapi.json                      this API as OpenAPI 3.1 (also: zarr-gateway openapi)
GET /docs                              the same, rendered (viewer loaded from jsDelivr)
```

`NAME.zarr` stands for `NAME` with one of the known extensions (`.nc`,
`.nc4`, `.h5`, `.hdf5`, `.grib2`, `.grib`, `.json`, `.parq`, ...), or for
`NAME` itself, so
files without an extension work too. If several of these exist, e.g.
`tas.nc` and `tas.grib2`, the gateway answers 409 and the full file name is
needed: `tas.nc.zarr`. The `.zarr` suffix marks where the file path ends and
the Zarr key begins; the first segment ending in `.zarr` that names a file
wins, so directories named `*.zarr` work. The token sits in the path
because Zarr clients append keys to the base URL and lose query strings. Responses carry `ETag` (from the file identity) and
`Cache-Control: private`, answer `If-None-Match` with 304, and send CORS
headers including the private-network preflight Chrome asks for when a
public site such as gridlook talks to `127.0.0.1`.

## kerchunk references

Reference files are served like data files: `refs.json` as `refs.zarr`,
and a Parquet reference directory `refs.parq/` (fsspec's layout, as
`kerchunk.df.refs_to_dataframe` writes it) as `refs.zarr` too. The gateway
recognises them by content, so any name works.

- Chunks in zlib, LZ4, zstd or with a byte shuffle, and uncompressed ones,
  are handled like netCDF chunks: passed through for `python`, transcoded
  for `browser`. GRIB2 messages behind kerchunk's `grib` codec or
  gribscan's `gribscan.rawgrib` are decoded, as GRIB files are.
- Arrays in any other codec (Blosc, `fixedscaleoffset`, ...) are left out;
  `zarr-gateway inspect refs.json` says which and why.
- Parquet references are read one `refs.N.parq` at a time, when a chunk
  needs them, and kept in a cache of 256 MiB, so stores with millions of
  chunks open quickly.
- References may point to local files only: absolute paths, `file://`
  URLs, or paths relative to the reference file. `s3://`, `http://` and
  other remote URLs are refused, as are kerchunk's `gen` entries and nested
  groups (left out with a warning).
- **Referenced files must lie under a served directory**, otherwise the
  chunk is refused with 403. For a reference store under a public prefix,
  they must lie under a public prefix. Without this rule, anyone who can
  put a reference file into a served directory could read any file the
  gateway's account can, including its token and link key.

## Aggregates

Many files served as one store, e.g. the result of a search. Turned on by a
directory for the built stores in the config:

```toml
[aggregates]
dir         = "/var/lib/zarr-gateway/aggregates"
keep_unused = 30      # days until an unused aggregate is deleted; 0 = keep
max_files   = 10000   # per request, after expanding patterns
builds      = 2       # built (or computed) at the same time; more wait in line
reads       = 8       # files one build reads at the same time
compute_max_gb = 500  # most data one computation reads, GB; 0 = no limit
```

```console
$ curl -s -X POST "$GW/api/aggregates?token=$T" -H 'content-type: application/json' \
    -d '{"patterns": ["/work/bb1234/era5/*/r1i1p1/*_202[0-4]*.nc"]}'
{"id":"2cf2…","status":"building","store":"2cf2….zarr","status_url":"/api/aggregates/2cf2…","files":205,"files_read":0}
$ curl -s "$GW/api/aggregates/2cf2…?token=$T"
{"id":"2cf2…","status":"ready","store":"2cf2….zarr","files":205,"dims":{"lat":640,"lon":1280,"time":60},"variables":["clt","pr",…]}
```

The store is then `/a/{token}/{profile}/{store}`; `POST /api/links` with
`{"aggregate": id}` makes a signed link to it, and aggregates whose files
are all public need no token (`/a/-/...`).

- **Requests** name `files`, `patterns` or both, and optionally
  `concat_dim` (default `time`). Patterns work as in a shell, one directory
  level per `*`, `?` or `[...]`; `{tas,pr}` expands to one pattern per
  alternative; `**` is refused, and matching starts in a served directory.
  A pattern starting with `!` leaves out what it matches, from the files
  and all other patterns, in any order: every variable but `clh` is
  `.../day/*/v20221231/*.nc` with `!.../day/clh/*/*.nc`. A pattern that
  matches nothing, or an exclusion that excludes nothing, is refused
  (`400`), naming it; one written as a regular expression (`^clh`,
  `(tas|pr)`) gets a hint. `POST /api/patterns` with the same `files`
  and `patterns` answers what each entry would match, without joining:
  counts, problems, and per pattern its files by the name its first
  wildcard matched (`.../day/*/v1/*.nc` gives one group per variable,
  up to 1,000; none when each name has one file), with what exclusions
  take away. The answer comes at once (`201`, `Location` is the
  status URL); the files are read in the background. The same files always
  give the same id: asking again returns the stored aggregate, or builds it
  anew if a file changed.
- **Checks**: every variable covers every step exactly once, each file's
  steps are consecutive, dimensions, types, fill values and attributes
  that change the meaning of values (`units`, `scale_factor`, ...) match,
  and coordinates without time are identical (values compared up to
  1 MiB). The time bounds (`time_bnds`) belong to the time axis: they
  are taken from every file that has them, one value per step, and copies
  must agree. Scalar coordinates that variables disagree on, like CMOR's
  `height` (2 m for `tas`, 10 m for `sfcWind`) or `plev`, are copied per
  variable (`height_tas`, `height_sfcWind`) and each variable's
  `coordinates` attribute names its copy; the files of one variable must
  still agree. Grid mappings (`rotated_pole`, `crs`: variables named by a
  `grid_mapping` attribute or carrying `grid_mapping_name`) hold no data
  in CF, so only their attributes are compared, and all but descriptive
  ones (`long_name`, `comment`, ...) must match: another pole is another
  grid. Times in different units are converted, with their bounds.
  If anything does not fit, the status is `failed` with the problems and
  their files: overlaps once per pair of files, at most 1,000 problems
  (`more_errors` counts the rest); there is no outer join. Global and
  other variable attributes that differ are dropped and listed in
  `warnings`.
- **Builds** read `reads` files at a time (default 8) and close each
  before opening the next, so joining thousands of files needs neither
  many open files nor much memory (600 daily files: half a second, 35 MB
  on a local disk). netCDF4/HDF5 headers are read one HDF5 call at a time
  in the whole process, so `reads` helps them less (about 20% with
  file-system latency). With `log_level = "info"` or `-v` the log shows
  each build: its start, every 100 files with the rate and time left, and
  its end; `debug` or `-vv` adds the time of each file. At start the gateway raises its open-file limit to the hard limit
  (`ulimit -Hn`, at most 65,536); caches of open files keep to an eighth
  of it each.
- **Stored** as `{dir}/{id}.json`: the files with their size and mtime and
  the merged metadata, no byte ranges, so it grows with the number of
  files (about 200 bytes each), not with the number of chunks. A file
  changed since building gives `409`; serving refreshes the aggregate's
  mtime once a day, and those unused for `keep_unused` days are deleted.

## Computed means

Means over time and over area of a joined store or a single file, worked
out next to the data and stored as a store of their own, e.g. a 30-year
climatology of 2,000 daily files as twelve maps for gridlook, or the area
mean of a region as a time series. They live with the aggregates (the same
`[aggregates] dir`, the same slots, cleanup and links) and are on whenever
aggregates are.

```console
$ curl -s -X POST "$GW/api/computed?token=$T" -H 'content-type: application/json' \
    -d '{"aggregate": "2cf2…", "variables": ["tas", "pr"], "time": "month",
         "climatology": true, "range": ["1991", "2020"]}'
{"id":"8b1f…","status":"computing","store":"8b1f….zarr","status_url":"/api/computed/8b1f…",
 "description":"mean over time per month, all years together, 1991-01-01 to 2020-12-31","steps":21914,"steps_read":0}
$ curl -s "$GW/api/computed/8b1f…?token=$T"
{"id":"8b1f…","status":"ready",…,"dims":{"lat":640,"lon":1280,"time":12},"variables":["pr","tas"],"labels":["Jan","Feb",…]}
```

The result is `/a/{token}/{profile}/{store}` like a joined store; `POST
/api/links` with `{"aggregate": id}` links it, and means of files that are
all public need no token. `path` instead of `aggregate` computes on one
file. The same request gives the same id: the stored result if no input
changed, otherwise a new computation.

- **Over time**: `time` is `all` (the whole range), `year`, `season` (DJF,
  MAM, JJA, SON; December counts with the following January), `month` or
  `day`, each period on its own as xarray's `resample` (CDO's `yearmean`,
  `seasmean`, `monmean`, `daymean`); with `climatology` every year's month
  or season together, as xarray's `groupby` (CDO's `ymonmean`,
  `yseasmean`). A step belongs to the period its bounds' middle falls in,
  and counts by its length from the time bounds: a yearly mean of monthly
  data counts February less than January, as CDO's `yearmonmean` does
  (`yearmean` and xarray don't). Without bounds every step counts the
  same. Periods the data covers only in part (the first DJF of a range
  starting in January) are kept and named in `warnings`.
- **Range**: `range: [first, last]` with years, months or days (`1991`,
  `1991-06`, `1991-06-15`); either may be `null`.
- **Over area**: `area: true` weights each cell by its area: from the
  variable's `cell_measures` (`area: areacella`) if that variable is in the
  store; equally on HEALPix; or from one-dimensional latitude and longitude,
  rotated or not, as (sin lat₂ − sin lat₁) × (lon₂ − lon₁) between the
  cell bounds (halfway between the points if the file has none). Other
  grids (2D latitude and longitude, projected x/y, unstructured, reduced
  Gaussian) are refused unless they name their cell areas. CDO takes cell
  edges as great circles, so on coarse grids its `fldmean` differs a little
  (by up to 1% per cell area on a 15° grid, a few in a million on 1°). With
  both, each step's area mean comes first, then the mean over time.
- **Values**: missing values (`_FillValue`, `missing_value`, NaN) are left
  out and the weights rescaled to what is left; packed values are unpacked
  first. Sums are kept in 64-bit floats; results are float32 for float32 and
  small packed data, as with CDO, float64 otherwise. Their attributes are
  the input's without the packing, `cell_methods` extended (`time: mean
  within years time: mean over years` for a climatology), and the
  coordinates, bounds and grid mapping a map needs come along.
- **Checks** before answering, from the metadata: the variables exist and
  have the time dimension (first), area weights exist, the range holds
  steps (`400` with every reason), and the data to read is at most
  `compute_max_gb` (`413`). `GET /api/computed/offer` (and `compute` in a
  ready aggregate's status) says beforehand what a store offers: its time
  axis and, per variable, whether it has time and where its area weights
  would come from, or why there are none.
- **Running**: one pass over the data, `reads` time chunks at a time, in the
  same `builds` slots as joins; memory holds one field of sums per period
  being filled (twelve for a monthly climatology). Chunk data is read
  without HDF5's lock, so the threads help fully.
- **Stored** as `{dir}/{id}.json` with the values in `{id}.{n}.data` next
  to it, a new data file for every computation. A served result checks
  its inputs at most once a minute and answers `409` once one changed;
  asking again computes it anew.

```toml
[aggregates]
compute_max_gb = 500   # most data one computation reads, GB uncompressed; 0 = no limit
```

## Config file

Everything can also come from a TOML file, `zarr-gateway serve --config
gateway.toml`. Options given on the command line win, then the config file,
then the defaults:

| Setting | Command line | Config |
|---|---|---|
| directories | `DIR...` | `dirs` |
| public prefixes | `-p, --public DIR` (repeatable) | `public` |
| address | `-b, --bind` or `ZARR_GATEWAY_BIND` | `bind` (default `127.0.0.1:8321`) |
| token | `-t, --token` or `ZARR_GATEWAY_TOKEN`; `--no-token` | `token` (default: random) |
| config file | `-c, --config` or `ZARR_GATEWAY_CONFIG` | |
| python codec | `--python-codec` | `[encoding] python` (default `lz4`) |
| uncompressed data, python | `--python-raw` | `[encoding] python_raw` (default `compress`) |
| compressed data, python | `--python-native` | `[encoding] python_native` (default `pass-through`) |
| aggregates and computed means | | `[aggregates]` (off unless `dir` is set) |
| callers (service mode) | | `[callers.<name>]`, `min_uid`; see [Service mode](#service-mode) |
| peers allowed to connect | | `allow_from` (required in service mode) |
| HTTPS | | `[tls]` `cert`, `key` |
| log level | `-v` (info), `-vv` (debug), or `ZARR_GATEWAY_LOG` | `log_level`: `error`, `warn` (default), `info`, `debug` |

`DIR` and `--public` replace the lists from the config rather than adding
to them. Link and aggregate settings come from the config only.

The log goes to stderr. `info` adds the builds of aggregates (start, every
100 files with the rate and time left, end) and cleanup; `debug` adds every
request (method, path, status and time, with tokens and signed links shown
as `***`) and each file a build reads, with its time. `-v` and `-vv` win
over `ZARR_GATEWAY_LOG` (a full `tracing` filter, for experts), which wins
over `log_level`. The level applies to the gateway's own lines; libraries
stay at `warn`.

```toml
bind  = "127.0.0.1:8321"
token = "change-me"                 # leave out to generate one at start

dirs   = ["/work/bb1234", "/pool/data/ERA5"]   # what may be served (with the token)
public = ["/pool/data/ERA5"]                   # readable by anyone, no token; inside `dirs`

public_url = "https://gateway.example.org"     # base URL printed by `zarr-gateway link`
log_level  = "warn"                            # error, warn, info (builds), debug (requests, files read)

[links]
allow_public   = true               # the token holder may create signed links
default_expiry = 7                  # days, may be fractional; -1 = never
max_expiry     = 30                 # -1 = no limit
key_file       = "~/.config/zarr-gateway/link.key"   # created if missing (mode 0600)
# key          = "…"                # or the key itself, at least 32 characters

[encoding]
python     = "lz4"                  # re-encoding for python clients: zlib, lz4 or zstd
python_raw = "compress"             # uncompressed data: compress, or pass-through as stored
python_native = "pass-through"      # zlib/shuffle data: pass-through, or reencode with the python codec
```

Relative paths are relative to the config file. A file holding a secret
(`token`, `key`, the key file, the TLS key, or any config with callers)
must be owned by the gateway's user with mode 600, or by root with mode 640
(a system unit whose service user is in the file's group); the gateway
refuses to start otherwise, as ssh does for private keys.

String values may use environment variables: `${NAME}`, or
`${NAME:-default}` when the variable is unset or empty; `$$` is a literal
`$`. An unset variable without a default stops the gateway with an error
naming it. Variables are filled in after the file is parsed, so their
values cannot add settings.

```toml
token = "${ZG_TOKEN}"                 # secret from the environment: the file may stay readable
dirs  = ["/work/${PROJECT:-bb1234}", "${SCRATCH}/output"]

[links]
max_expiry = "${ZG_MAX_EXPIRY:--1}"   # numbers may come from variables too
key_file   = "${XDG_CONFIG_HOME:-${HOME}/.config}/zarr-gateway/link.key"
```

A `token` or `key` made only of variable references keeps the secret out
of the file, so the file may be readable, e.g. in a deployment repository,
with the secret coming from a systemd `EnvironmentFile` or a container
secret. A default written in the file (`${ZG_TOKEN:-...}`) counts as a
secret in the file.

## Signed links

A signed link opens one file for anyone until it expires, without the
token: `/s/<payload>.<signature>/<profile>/<file name>.zarr`. The payload
holds the file's path and the expiry; the signature is HMAC-SHA256 with the
link key. The gateway keeps no state, so links survive restarts and work on
every instance that shares the key.

```console
$ zarr-gateway link --config gateway.toml /work/bb1234/run1/tas.nc --expires 3
/work/bb1234/run1/tas.nc (valid until 2026-12-01 21:30 UTC)
  browser: https://gateway.example.org/s/eyJ2Ijox….Xk3q…/browser/tas.zarr
  python:  https://gateway.example.org/s/eyJ2Ijox….Xk3q…/python/tas.zarr
```

The portal has a "Create public link" button for the same, backed by
`POST /api/links`. Every request through a link checks the signature, the
expiry, `max_expiry`, and that the file is still under `dirs`, so tightening
the config takes effect for existing links too. A single link cannot be
revoked early; replacing the key revokes all of them. To share many files
as one store, aggregate them first and link the result.

## Service mode

For a gateway behind Freva: services call the API with caller tokens,
users get signed links.

```toml
allow_from = ["10.50.1.12"]            # the proxy and the services; required

[links]
key_file = "${CREDENTIALS_DIRECTORY}/link.key"

[callers.freva-ces]                    # zarr-gateway caller-token freva-ces
hashes = ["<sha256 of its token>"]
```

- Callers send `Authorization: Bearer zgc_...` and name the user each
  request is for; the gateway checks that user's permissions (NSS groups,
  mode bits, POSIX ACLs, every parent directory) before it makes a link,
  an aggregate or a computed mean.
- Data is read only through signed links (v2, naming caller and user),
  with lifetimes per caller for user links and shared links. `/z/`, `/a/`,
  the portal and pattern matching are off.
- Every decision and refusal is audited as a JSON line in the journal
  (`journalctl -u zarr-gateway ZG_AUDIT=1 -o cat`).
- Only peers in `allow_from` get an answer; `[tls]` serves HTTPS and
  reloads on SIGHUP. Users' clients reach the gateway through nginx, for
  links only.

[Service mode](https://zarr-gateway.readthedocs.io/en/latest/service-mode/)
in the docs has the trust model and every setting;
[systemd](https://zarr-gateway.readthedocs.io/en/latest/deployment/systemd/)
and [reverse proxies](https://zarr-gateway.readthedocs.io/en/latest/deployment/proxies/)
the deployment, with the files in [contrib/](contrib).

## Demo behind nginx

`demo/` puts nginx in front of the gateway, with a page that turns a file
path into its Zarr URLs, joins many files into one store, computes means
over time or area of either, shows the metadata, charts series and opens
maps in gridlook, all on one origin:

```console
$ just demo /work/bb1234/run1 --public /work/bb1234/run1/shared
```

See [demo/README.md](demo/README.md).

## Local mode safety

- A random token is required by default, also on `127.0.0.1`: on shared
  login nodes other users can reach your loopback ports.
- `--no-token` is refused unless the address is loopback.
- The gateway refuses to run as root in local mode. As root it runs only in
  service mode, reading every file as the user a request is for.
- Every path is resolved and must end up under one of the served
  directories; `..` and symlinks pointing outside are refused. Paths outside
  get 403 whether they exist or not, so the gateway cannot be used to probe
  the file system.
- There is no directory listing: you can only open files whose path you know.
- Without the token, files outside public prefixes all answer 401, whether
  they exist or not.

## Installing

```console
pip install zarr-gateway                          # wheel with the binary
docker pull ghcr.io/freva-org/zarr-gateway        # container image
```

Binaries for x86_64 and aarch64 Linux (glibc 2.28 and later) are on the
[releases page](https://github.com/freva-org/zarr-gateway/releases), with a
`nightly` pre-release built from `main`. A conda-forge recipe is in
`contrib/conda/`. See
[Installing](https://zarr-gateway.readthedocs.io/en/latest/#installing).

## Building

```console
cargo build --release          # target/release/zarr-gateway, one executable
just wheel                     # the Python wheel, as releases build it
just image                     # the container image
```

libhdf5 is compiled from source and linked statically (needs `cmake` and a C
compiler); the binary only depends on the system libc. To link a shared
libhdf5 (1.14 or later) instead, as the conda package does, build with
`--no-default-features` and point `HDF5_DIR` at its prefix. For a binary that runs
on older systems (e.g. RHEL 8, glibc 2.28):

```console
cargo install cargo-zigbuild
cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.28
```

With Nix: `nix develop` for a shell with the toolchain and test
dependencies, `nix build` for the package.

## Testing

```console
cargo test --workspace                                   # unit tests
pip install -r tests/conformance/requirements.txt
pytest tests/conformance                                 # as a normal user
```

The conformance suite generates netCDF3/netCDF4/HDF5/GRIB2 files covering
each supported feature, serves them, and checks that xarray reading through
the gateway gets exactly what reading the file directly gets: bit-for-bit
undecoded values, decoded values, dimensions and attributes, for both
profiles. GRIB fields are compared with ecCodes, including coordinates. It
also covers tokens, path confinement, 404s, ETags, HEAD and CORS. Joined
stores are compared with `xr.open_mfdataset`, computed means with xarray's
`resample`, `groupby` and `weighted` and, where `cdo` is installed, with
CDO's `monmean`, `seasmean`, `ymonmean`, `yearmonmean` and `fldmean`.

`bench/replay.py` replays gridlook's request pattern (metadata, coordinates,
then one time step at a time over six connections) and reports per-chunk
server time; `bench/make_bench_data.py` creates test files.

## Roadmap

1. ~~Local mode, netCDF3/netCDF4/GRIB2, Zarr v2~~ (this release)
2. ~~Several clients: service mode with named caller tokens, users named
   by their caller and checked against the file system, reads through
   signed links only, audit, allowlist and TLS~~ (next: several gateways
   behind a load balancer)
3. ~~kerchunk references, JSON and Parquet~~
4. ~~Aggregation: many files merged into one store, by time and by variable~~
   (next: GRIB and kerchunk inputs, a CLI)
5. ~~Computed means over time and area~~ (next: sum, minimum, maximum and
   the like; renaming variables and attributes)
6. Access events for tiering systems; staging of offline files
7. Zarr v3 output (and HTTP `Range` on chunks, for sharding)
8. Data in S3: an S3 reader behind the file layer (signed ranged GETs, no
   AWS SDK). First kerchunk references pointing to `s3://`, netCDF3 and
   GRIB, which need no libhdf5; then netCDF4/HDF5 through an HDF5 file
   driver that reads through it. Access: public buckets read anonymously;
   private ones with the gateway's own read-only credentials, each user's
   access checked once by S3 itself when a link is made (a `HEAD` with a
   presigned URL or credentials the caller passes), never storing users'
   keys.

## License

MIT License, see [LICENSE](LICENSE).
