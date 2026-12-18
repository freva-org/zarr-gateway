"""Command-line behaviour: inspect output and serve guardrails."""

from __future__ import annotations

import json
import signal
import subprocess

from conftest import TOKEN, _start


def run(binary, *args, timeout=60):
    return subprocess.run([str(binary), *args], capture_output=True, text=True, timeout=timeout)


def test_inspect_json(binary, fixture_dir):
    out = run(binary, "inspect", "--json", str(fixture_dir / "nc4_shuffle_zlib.nc"),
              str(fixture_dir / "grib_multi.grib2"))
    assert out.returncode == 0, out.stderr
    reports = json.loads(out.stdout)
    nc, grib = reports
    assert nc["format"] == "netcdf4"
    tas = next(a for a in nc["arrays"] if a["name"] == "tas")
    assert tas["stored"] == "shuffle(4)+zlib(4)"
    assert tas["served"]["python"]["mode"] == "pass-through"
    assert tas["served"]["browser"]["mode"] == "transcode"
    t = next(a for a in grib["arrays"] if a["name"] == "t")
    assert t["dims"] == ["time", "isobaricInhPa", "latitude", "longitude"]


def test_inspect_table(binary, fixture_dir):
    out = run(binary, "inspect", str(fixture_dir / "nc3_classic.nc"))
    assert out.returncode == 0
    assert "netcdf3-classic" in out.stdout
    assert "compress to shuffle(4)+lz4" in out.stdout
    out = run(binary, "inspect", "--python-raw", "pass-through", str(fixture_dir / "nc3_classic.nc"))
    assert "pass-through" in out.stdout


def test_inspect_rejects_unknown_files(binary, tmp_path):
    junk = tmp_path / "junk.bin"
    junk.write_bytes(b"not a data file")
    out = run(binary, "inspect", str(junk))
    assert out.returncode == 2


def test_refuses_public_bind_without_token(binary, fixture_dir):
    out = run(binary, "serve", str(fixture_dir), "--bind", "0.0.0.0:0", "--no-token")
    assert out.returncode == 2
    assert "without a token" in out.stderr


def test_openapi_command(binary):
    out = run(binary, "openapi")
    assert out.returncode == 0
    spec = json.loads(out.stdout)
    assert spec["info"]["title"] == "zarr-gateway"


def test_sigterm_stops_cleanly(binary, fixture_dir):
    """systemd stops units with SIGTERM: exit 0, not killed by the signal."""
    proc, _ = _start(binary, [fixture_dir], ["--token", TOKEN])
    proc.send_signal(signal.SIGTERM)
    assert proc.wait(timeout=15) == 0
