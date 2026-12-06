# Demo: zarr-gateway behind nginx

A proof of concept to show around: type the path of a netCDF, HDF5 or GRIB
file, get its Zarr URLs, see its metadata, and open it on gridlook's globe,
full screen if you like. Or join many files into one store, and compute
means over time or area of either, next to the data. nginx serves
everything from one origin:

```
browser ── nginx :8080 ─┬─ /             the page (demo/ui)
                        ├─ /gridlook/    a copy of gridlook
                        └─ /z/-/  /a/-/  /s/
                           /api/links  /api/aggregates  /api/patterns  /api/computed
                                         zarr-gateway on 127.0.0.1:8321
```

## Start it

```console
$ just demo /work/bb1234/run1 --public /work/bb1234/run1/shared
```

or without just, after `cargo build --release`:

```console
$ demo/run.sh /work/bb1234/run1 --public /work/bb1234/run1/shared
```

This starts the gateway on loopback, serving the files under the given
directories, then nginx on `127.0.0.1:8080` in the foreground. Open
<http://127.0.0.1:8080/>. Ctrl-C stops both.

Needs `nginx` (NixOS: `nix shell nixpkgs#nginx`, Debian/Ubuntu:
`apt install nginx-light`), `curl`, and `unzip` or `python3`. Nothing runs
as root: nginx writes only to `demo/run/`, which also holds the logs.

The first start downloads two things into `demo/run/` and checks them
against pinned SHA-256 hashes:

- gridlook 1.9.0, the build inside the `jupyter-gridlook` wheel on PyPI,
  which is made to run under a sub-path;
- `@freva-org/data-inspector` 2610.1.1 from npm, for the metadata view
  waterpark uses.

## In Docker

To try it without nginx on your machine:

```console
$ echo "DATA=$HOME/data" > demo/.env
$ docker compose -f demo/compose.yaml up --build
```

or `just demo-docker ~/data`, then open <http://localhost:8080/>.

- `DATA` is mounted read-only **at the same path** inside the container,
  so you type the same paths as on your machine, and kerchunk references
  work unchanged as long as the files they point to lie under `DATA`.
- `PORT` (8080) and `BIND` (127.0.0.1; `0.0.0.0` lets others in) go into
  `demo/.env` too. Keeping the settings there means `docker compose down`
  and friends find them.
- The first build takes a few minutes: HDF5 is compiled from source. The
  first start downloads gridlook and the metadata view into a volume, so
  later starts work offline.
- The container runs as uid 10001, so the files must be readable by others.
- `docker compose -f demo/compose.yaml down` stops it; `down -v` also
  deletes the volume with the downloads and the link key. `podman compose`
  works with the same file.

## What the page does

For a file under a `--public` prefix it hands out the plain URL, which
names the file: `/z/-/python/work/bb1234/run1/shared/tas.zarr`. For
everything else it asks the gateway for a signed link, valid for one day
(`demo/gateway.toml`): `/s/<link>/python/tas.zarr`. Either way you get

- the URL for xarray and zarr-python, and one for gridlook and zarr.js,
- an `xr.open_zarr(...)` snippet,
- the metadata as xarray shows it,
- **Visualise**: gridlook over the whole window. **Full screen** in its bar
  hides everything else; Esc comes back.

`?path=/work/...` in the page's address opens a file right away, so you can
prepare the files to show as bookmarks.

**Add** puts the path into a list instead, to join several files into one
store. Add files one by one, or patterns (`/work/bb1234/era5/*/r1i1p1/*_202[0-4]*.nc`;
Enter adds a pattern, as it cannot be inspected on its own), or paste
several lines at once. Each entry shows how many files it matches, and a
pattern lists what its first `*` matched (with `.../day/*/v1/*.nc`, the
variables): click a name to leave it out, click again to put it back.
More than 30 names are folded under "Choose among N directories", with a
filter field (type `cl` for `clh`, `cll`, `clt`, ...).
**Exclude** leaves out whatever the field matches, e.g. some years of one
variable. Pick the dimension to join along (the first file's
dimensions are suggested) and press **Join files**: the page shows how
many headers the gateway has read. If the files do not fit together, a
table lists every problem with its file; otherwise you get the same card
as for one file, with the dimensions, the variables and what was left out.
The list is kept in the page's address (`join=`), so a reload or a
bookmark brings it back.
Joined stores live in `demo/run/aggregates/` and go after 30 days unused.

**Compute** appears under the card of a file or a joined store: pick
variables (click to add or remove), a mean over time, per year, season,
month or day, or all years together (a climatology), a mean over area, or
both, and a range of years, months or days. The line below says what that
is in CDO and in xarray, and about how much it reads; a mean over area is
offered for variables whose cell areas the gateway can work out, with
where they come from or why not. **Compute** shows the steps read, then a
card of its own: means with maps open in gridlook, series (anything over
area) are charted on the page, with the value under the pointer and a CSV
download. Either way you get its URLs and an `xr.open_zarr(...)` snippet.
Computed stores live next to the joined ones and go the same way.

## Showing it to others

By default nginx listens on loopback only. Three ways to reach it:

- **SSH tunnel** from your laptop: `ssh -L 8080:localhost:8080 HOST`, then
  open <http://localhost:8080/> there.
- **Open the port**: `--listen 0.0.0.0:8080`. The page builds URLs from the
  address in the browser, so they work for everyone who uses the same one.
- **Behind an https proxy** that forwards, say,
  `https://demo.example.org/zarr/` to nginx: add
  `--public-url https://demo.example.org/zarr`, and the page hands out URLs
  under that address. It reads everything itself relative to its own
  address, so a path prefix works.

`--public-url` changes only the URLs the page hands out (and the "new tab"
links). The page and the globe inside it keep using the address in the
browser, so the demo still works when you reach it through a tunnel.

## Why gridlook is served from here

<https://gridlook.pages.dev> is https. It cannot read Zarr from a plain http
address (mixed content), and recent Chrome asks for permission before a
public site reads from a private network. Served from the same origin as
the data, gridlook has neither problem. Once the gateway runs behind https
under a public name, the hosted gridlook works as well.

## Security, as far as a demo goes

- The gateway listens on loopback and gets a fresh random token per start.
  Only nginx knows it: it adds the token to `POST /api/links`,
  `/api/aggregates` and `POST /api/patterns`, and does not
  proxy `/z/{token}/...` at all. Through nginx, only files under public
  prefixes and signed links can be read.
- Anyone who reaches nginx can create links to every file under the served
  directories. That is the gap hardened mode closes (who is asking, and may
  they read the file). Keep `--listen` on loopback or a network you trust.
- The link key lives in `demo/run/link.key`, so links survive restarts.
  Delete it to invalidate every link handed out so far.
- `demo/run/nginx.conf` contains the token and is created with mode 600.

## Gateway and page on different hosts

The gateway runs where the data is, say a Levante node, and the page on a
host your colleagues can reach, say a VM:

```
browser ──> demo host :8080 (nginx) ── /z/-/  /s/  /api/links ──> gateway host :8321
                                    └─ /  /gridlook/  served by the demo host
```

Only the demo host talks to the gateway; people need no route to it. The
gateway hands out paths only, never its own address, and the page puts its
own in front, so every URL names the demo host:
`http://demo-host:8080/s/<link>/python/tas.zarr`.

`demo/systemd/` has what this takes.

### On the gateway host

```console
$ just dist                      # a binary for glibc 2.28, as on Levante
$ scp target/x86_64-unknown-linux-gnu/release/zarr-gateway levante:.local/bin/
```

There, install `demo.toml` (port, directories, token; mode 600) and the user
unit `zarr-gateway@.service`, then
`systemctl --user enable --now zarr-gateway@demo`. The comments in both
files have the steps. For joining files, add an `[aggregates]`
section with a `dir` to that config (see the main README); without it the
page says the gateway does not join files.

A user unit on a compute node needs a running user systemd instance, and
lingering to survive your logout, which sites may not allow; Slurm may also
clean up when your allocation ends. If `systemctl --user status` does not
answer there, run the same command as a batch job:

```bash
#!/bin/bash
#SBATCH --job-name=zarr-gateway --partition=shared --account=<project>
#SBATCH --time=12:00:00 --cpus-per-task=8 --mem=16G
exec ~/.local/bin/zarr-gateway serve --config ~/.config/zarr-gateway/demo.toml
```

### On the demo host

It needs nginx, curl and this repository (or its `demo/` folder) in
`/opt/zarr-gateway`, not the gateway binary. Install the system unit
`zarr-gateway-demo.service` and its settings in `/etc/zarr-gateway-demo.env`:
the gateway's address and token, where nginx listens, and the directories
to offer as shortcuts. Check that the gateway answers from there first:
`curl http://gateway-host:8321/healthz`. If the gateway moves to another
node, change `GATEWAY` and restart the unit.

Set `public_url` in the gateway's `demo.toml` to the demo page's address
too: `zarr-gateway link` on the gateway host then prints links your
colleagues can open.

### https

If the demo host already runs nginx with a certificate, let it forward a
path to the demo and strip the prefix, with the demo on loopback
(`LISTEN=127.0.0.1:8080`) and `PUBLIC_URL=https://demo.example.org/zarr`:

```nginx
location /zarr/ {
    proxy_pass http://127.0.0.1:8080/;
    proxy_buffering off;
}
```

The page loads everything relative to its own address, so it works under
the prefix as it is.

### Before inviting people

- The gateway runs as your account. Anyone who can open the page can get a
  link to any file under `dirs` that your account can read, so point `dirs`
  at data meant for the audience.
- Between the two hosts it is plain http, and link requests carry the token.
  Keep the gateway's port to the demo host where a firewall allows it.

## Options

```
demo/run.sh [OPTIONS] DIR...
  -l, --listen ADDR:PORT   where nginx listens [127.0.0.1:8080]
  -u, --public-url URL     address used in the URLs the page hands out
  -p, --public DIR         plain URLs for files under DIR (repeatable)
  -g, --gateway ADDR:PORT  where the gateway listens [127.0.0.1:8321]
  -c, --config FILE        gateway config [demo/gateway.toml]
      --upstream HOST:PORT use a gateway that is already running
      --bin FILE           gateway binary [target/release/zarr-gateway]
```

With `--upstream`, nginx goes in front of a gateway you started yourself,
for example on another node. Set `ZARR_GATEWAY_TOKEN` to its token (or
leave it unset for one started with `--no-token`), and enable
`links.allow_public` in its config if the page should hand out links.
Directories given then only appear as shortcuts on the page: absolute paths
on the gateway's host, which need not exist where the page runs.

## Files

| | |
|---|---|
| `run.sh` | starts the gateway and nginx; downloads gridlook and the metadata view |
| `nginx.conf.in` | the nginx config; `run.sh` fills in paths, ports and the token |
| `gateway.toml` | the gateway's settings for the demo: links and encoding |
| `ui/` | the page: `index.html`, `app.js`, `app.css` |
| `systemd/` | units, config and env file for the gateway and the page on different hosts |
| `Dockerfile`, `compose.yaml` | the demo in a container |
| `run/` | created on start, not in git: rendered config, logs, downloads, link key |
