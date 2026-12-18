# zarr-gateway development commands. Run `just` to list them.
#
# Overrides: ZG_BIND (default 127.0.0.1:8321) and ZG_TOKEN (default "dev").
# Python: .venv if it exists (`just venv`), otherwise python3 from PATH,
# which inside `nix develop` already has the test dependencies.

set shell := ["bash", "-euo", "pipefail", "-c"]

bind := env("ZG_BIND", "127.0.0.1:8321")
token := env("ZG_TOKEN", "dev")
python := if path_exists(".venv/bin/python") == "true" { ".venv/bin/python" } else { "python3" }
bin := "target/release/zarr-gateway"
bench_dir := "target/bench"
just := just_executable()

# List all recipes
default:
    @{{just}} --list --unsorted

# Debug build
[group('build')]
build:
    cargo build

# Release build: target/release/zarr-gateway
[group('build')]
release:
    cargo build --release

# Release binary for older glibc such as Levante's 2.28 (needs cargo-zigbuild and zig)
[group('build')]
dist:
    cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.28
    @echo "-> target/x86_64-unknown-linux-gnu/release/zarr-gateway"

# Python wheel with the binary in dist/, as the release builds it (needs maturin)
[group('build')]
wheel:
    maturin build --release --out dist

# Container image zarr-gateway:dev, built from source
[group('build')]
image:
    docker build -t zarr-gateway:dev .

# Type-check all crates and tests without producing binaries
[group('build')]
check:
    cargo check --workspace --all-targets

# Format all code
[group('build')]
fmt:
    cargo fmt --all

# Fail if code is not formatted (as in CI)
[group('build')]
fmt-check:
    cargo fmt --all --check

# Clippy with warnings as errors (as in CI)
[group('build')]
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Build and open the API docs
[group('build')]
doc:
    cargo doc --workspace --no-deps --open

# Remove build output and test leftovers (keeps .venv)
[group('build')]
clean:
    cargo clean
    rm -rf .pytest_cache tests/conformance/fixtures

# Serve one or more directories with a fixed token, so links stay valid across restarts
[group('run')]
[positional-arguments]
serve +dirs: release
    {{bin}} serve --bind {{bind}} --token {{token}} "$@"

# Serve with a config file (token, directories, public prefixes, links)
[group('run')]
serve-config config *args: release
    {{bin}} serve --config {{quote(config)}} {{args}}

# Signed link to FILE with the key from CONFIG, valid for DAYS (-1: never)
[group('run')]
link config file days="7": release
    {{bin}} link --config {{quote(config)}} {{quote(file)}} --expires {{days}}

# Demo behind nginx: a page that turns paths into Zarr URLs, with gridlook (see demo/README.md)
[group('run')]
[positional-arguments]
demo +args: release
    demo/run.sh "$@"

# The demo in Docker, serving the files under DATA (see demo/README.md)
[group('run')]
demo-docker data port="8080":
    DATA={{quote(absolute_path(data))}} PORT={{port}} docker compose -f demo/compose.yaml up --build

# Like serve, but rebuild and restart on changes to code or the portal page (needs watchexec)
[group('run')]
[positional-arguments]
dev +dirs:
    watchexec -r -e rs,html,toml -- cargo run -- serve --bind {{bind}} --token {{token}} "$@"

# Show what the gateway makes of FILES (add --json for the full description)
[group('run')]
inspect +files:
    cargo run --release -q -- inspect {{files}}

# Write the HTTP API as OpenAPI 3.1 to FILE
[group('run')]
openapi file="openapi.json":
    cargo run --release -q -- openapi > {{quote(file)}}
    @echo "-> {{file}}"

# Zarr URL of the file at PATH on a running `just serve` / `just dev` (PROFILE: python or browser)
[group('run')]
url path profile="python":
    @{{python}} -c 'import os, sys, urllib.parse as u; p = os.path.abspath(sys.argv[4]); h, _, n = p.rpartition("/"); s, d, e = n.rpartition("."); n = s if d and s and e.lower() in "nc nc4 netcdf cdf h5 hdf5 he5 hdf grib2 grb2 grib grb json parq parquet".split() else n; print(f"http://{sys.argv[1]}/z/{sys.argv[2]}/{sys.argv[3]}" + u.quote(f"{h}/{n}.zarr"))' {{bind}} {{token}} {{profile}} {{quote(path)}}

# Rust unit tests (extra ARGS go to cargo test)
[group('test')]
test *args:
    cargo test --workspace {{args}}

# Create .venv with the Python test dependencies (not needed inside `nix develop`)
[group('test')]
venv:
    python3 -m venv .venv
    .venv/bin/pip install -q -r tests/conformance/requirements.txt

# Conformance suite against the release binary; run as a normal user, not root (ARGS go to pytest)
[group('test')]
conformance *args: release
    ZG_BIN={{bin}} {{python}} -m pytest tests/conformance -q {{args}}

# Everything CI runs
[group('test')]
ci: fmt-check lint test conformance docs

# Build the docs site into site/ (Zensical; units and proxy configs come from contrib/)
[group('docs')]
docs: docs-venv
    .venv-docs/bin/zensical build --clean

# Serve the docs site with live reload on http://127.0.0.1:8000
[group('docs')]
docs-serve: docs-venv
    .venv-docs/bin/zensical serve

# Create .venv-docs with Zensical
[group('docs')]
docs-venv:
    test -x .venv-docs/bin/zensical || (python3 -m venv .venv-docs && .venv-docs/bin/pip install -q -r docs/requirements.txt)

# Create the benchmark files in target/bench
[group('bench')]
bench-data:
    {{python}} bench/make_bench_data.py {{bench_dir}}

# Replay gridlook's request pattern against FILE in target/bench (ARGS go to replay.py, e.g. --steps 2)
[group('bench')]
bench file="small.nc" profile="browser" *args: release
    #!/usr/bin/env bash
    set -euo pipefail
    [ -f {{bench_dir}}/{{file}} ] || {{just}} bench-data
    port=8399
    {{bin}} serve {{bench_dir}} --bind 127.0.0.1:$port --token bench >/dev/null 2>&1 &
    pid=$!
    trap 'kill $pid 2>/dev/null' EXIT
    for _ in $(seq 50); do
        curl -sf "http://127.0.0.1:$port/healthz" >/dev/null && break
        sleep 0.1
    done
    store="$(realpath {{bench_dir}}/{{file}})"
    {{python}} bench/replay.py "http://127.0.0.1:$port/z/bench/{{profile}}${store%.*}.zarr" {{args}}

# Benchmark all bench files with both profiles
[group('bench')]
bench-all: release
    @for f in small.nc small.grib2 large.grib2; do for p in python browser; do echo "== $f ($p)"; {{just}} --no-deps bench $f $p; done; done
