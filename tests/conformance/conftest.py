"""Shared fixtures: generate the test files and run one gateway over them.

The binary is taken from $ZG_BIN, else target/release, else target/debug.
The gateway refuses to run as root, so run the suite as a normal user.
"""

from __future__ import annotations

import os
import subprocess
import sys
import time
import urllib.parse
import urllib.request
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
TOKEN = "conformance-token"


def gateway_binary() -> Path:
    if os.environ.get("ZG_BIN"):
        return Path(os.environ["ZG_BIN"])
    for profile in ("release", "debug"):
        candidate = REPO / "target" / profile / "zarr-gateway"
        if candidate.exists():
            return candidate
    pytest.exit("zarr-gateway binary not found: run `cargo build` or set ZG_BIN", 2)


@pytest.fixture(scope="session")
def fixture_dir(tmp_path_factory) -> Path:
    out = tmp_path_factory.mktemp("fixtures")
    # In a subprocess: netCDF4 and h5py may bundle different HDF5 builds,
    # and loading both into one process can crash it.
    subprocess.run([sys.executable, str(HERE / "make_fixtures.py"), str(out)], check=True,
                   stdout=subprocess.DEVNULL)
    return out


EXTENSIONS = {"nc", "nc4", "netcdf", "cdf", "h5", "hdf5", "he5", "hdf", "grib2", "grb2", "grib", "grb",
              "json", "parq", "parquet"}


def store_path(path: str) -> str:
    """tas.nc -> tas.zarr; other names get .zarr appended."""
    head, _, name = path.rpartition("/")
    stem, dot, ext = name.rpartition(".")
    if dot and stem and ext.lower() in EXTENSIONS:
        name = stem
    return f"{head}/{name}.zarr" if head or path.startswith("/") else f"{name}.zarr"


class Gateway:
    def __init__(self, base: str, root: Path):
        self.base = base
        self.root = root

    def url(self, name: str, profile: str = "python", token: str = TOKEN) -> str:
        """Zarr URL of `name`, relative to the root (or absolute)."""
        return self.url_for(os.path.join(self.root, name), profile, token)

    def url_for(self, path: str, profile: str = "python", token: str = TOKEN) -> str:
        """Zarr URL of the file at absolute `path`: the extension replaced by `.zarr`."""
        return f"{self.base}/z/{token}/{profile}{urllib.parse.quote(store_path(str(path)))}"


    def get(self, path: str, headers: dict | None = None, method: str = "GET"):
        """Return (status, headers, body) without raising on HTTP errors."""
        req = urllib.request.Request(
            path if path.startswith("http") else self.base + path,
            headers=headers or {},
            method=method,
        )
        try:
            with urllib.request.urlopen(req, timeout=30) as r:
                return r.status, dict(r.headers), r.read()
        except urllib.error.HTTPError as e:
            return e.code, dict(e.headers), e.read()


def _start(binary: Path, roots: list[Path], extra: list[str], env: dict | None = None, preexec_fn=None):
    if os.geteuid() == 0:
        pytest.exit("run the conformance suite as a normal user (the gateway refuses root)", 2)
    proc = subprocess.Popen(
        [str(binary), "serve", *map(str, roots), "--bind", "127.0.0.1:0", *extra],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        env=env,
        preexec_fn=preexec_fn,
    )
    deadline = time.time() + 30
    base = None
    while time.time() < deadline:
        line = proc.stdout.readline()
        if not line:
            break
        if line.startswith("Listening:"):
            base = line.split()[1]
            break
    if base is None:
        proc.kill()
        raise RuntimeError("gateway did not start:\n" + (proc.stdout.read() or ""))
    return proc, base


@pytest.fixture(scope="session")
def gateway(fixture_dir) -> Gateway:
    proc, base = _start(gateway_binary(), [fixture_dir], ["--token", TOKEN])
    yield Gateway(base, fixture_dir)
    proc.terminate()
    proc.wait(timeout=10)


@pytest.fixture(scope="session")
def binary() -> Path:
    return gateway_binary()
