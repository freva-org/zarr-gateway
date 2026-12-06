"""Means over time and area over HTTP, compared with xarray and, where it
is installed, with CDO."""

from __future__ import annotations

import glob
import os
import shutil
import subprocess
import sys
import time

import numpy as np
import pytest
import xarray as xr

from conftest import HERE, TOKEN, _start, gateway_binary
from test_aggregates import call, join
from test_links import KEY, write_config

CDO = shutil.which("cdo")


@pytest.fixture(scope="module")
def site(tmp_path_factory):
    """Files to compute means of, a public prefix, links and aggregates on."""
    base = tmp_path_factory.mktemp("computed")
    data = base / "data"
    subprocess.run([sys.executable, str(HERE / "make_computed.py"), str(data)], check=True)
    config = write_config(base / "gateway.toml", f"""
token = "{TOKEN}"
dirs = ["data"]
public = ["data/pub"]

[links]
allow_public = true
key = "{KEY}"

[aggregates]
dir = "joined"
""")
    proc, url = _start(gateway_binary(), [], ["--config", str(config)])
    yield url, data, base
    proc.terminate()
    proc.wait(timeout=10)


def compute(url, timeout=60, expect=(200, 201), **body):
    """Ask for a computation and wait until it is ready (or failed)."""
    status, headers, answer = call(f"{url}/api/computed", body)
    assert status in expect, answer
    if status not in (200, 201):
        return status, answer
    assert headers["location"] == f"/api/computed/{answer['id']}"
    deadline = time.time() + timeout
    while answer["status"] == "computing":
        assert time.time() < deadline, answer
        time.sleep(0.2)
        status, _, answer = call(url + answer["status_url"])
        assert status == 200, answer
    return status, answer


def opened(url, answer, profile="python"):
    assert answer["status"] == "ready", answer
    return xr.open_zarr(f"{url}/a/{TOKEN}/{profile}/{answer['store']}", consolidated=True)


def files(data, layout, var):
    return sorted(glob.glob(f"{data}/{layout}/{var}/*.nc"))


def reference(data, layout, *variables):
    return xr.merge([xr.open_mfdataset(files(data, layout, v), combine="by_coords", data_vars="minimal",
                                       coords="minimal", compat="override") for v in variables],
                    compat="override").load()


def close(a, b, rtol=1e-6, atol=1e-6):
    a, b = np.asarray(a, dtype="f8"), np.asarray(b, dtype="f8")
    assert a.shape == b.shape, (a.shape, b.shape)
    assert np.array_equal(np.isnan(a), np.isnan(b)), "missing values differ"
    np.testing.assert_allclose(a, b, rtol=rtol, atol=atol, equal_nan=True)


def area_weights(lat, lon):
    """Cell areas as the gateway works them out: bounds halfway between the
    points, (sin lat2 - sin lat1) times the longitude width."""
    def edges(x, limit=None):
        e = np.concatenate([[x[0] - (x[1] - x[0]) / 2], (x[1:] + x[:-1]) / 2, [x[-1] + (x[-1] - x[-2]) / 2]])
        return np.clip(e, -limit, limit) if limit else e
    la, lo = edges(np.asarray(lat), 90), edges(np.asarray(lon))
    wlat = np.abs(np.diff(np.sin(np.deg2rad(la))))
    wlon = np.abs(np.diff(lo))
    return xr.DataArray(wlat[:, None] * wlon[None, :], dims=(lat.dims[0], lon.dims[0]))


@pytest.fixture(scope="module")
def days(site):
    url, data, _ = site
    ready = join(url, patterns=[f"{data}/days/*/*.nc"])
    assert ready["status"] == "ready", ready
    return ready


@pytest.mark.parametrize("per, climatology, resample", [
    ("all", False, None),
    ("year", False, "YS"),
    ("season", False, "QS-DEC"),
    ("month", False, "MS"),
    ("month", True, "month"),
    ("season", True, "season"),
])
def test_time_means_like_xarray(site, days, per, climatology, resample):
    url, data, _ = site
    _, answer = compute(url, aggregate=days["id"], variables=["tas", "pr"], time=per,
                        climatology=climatology)
    ds = opened(url, answer)
    ref = reference(data, "days", "tas", "pr")
    if resample is None:
        expected = ref.mean("time").expand_dims("time")
    elif climatology:
        expected = ref.groupby(f"time.{resample}").mean()
        if resample == "season":
            expected = expected.sel(season=["DJF", "MAM", "JJA", "SON"])
            assert answer["labels"] == ["DJF", "MAM", "JJA", "SON"]
        else:
            assert answer["labels"][:2] == ["Jan", "Feb"]
    else:
        expected = ref.resample(time=resample).mean()
    for var in ("tas", "pr"):
        close(ds[var].values, expected[var].values, rtol=1e-5)
        assert ds[var].dtype == np.float32
        assert ds[var].dims == ("time", "lat", "lon")
    assert len(answer["dates"]) == ds.sizes["time"]
    # Everything a map needs is there, the packing is gone.
    assert "lat" in ds.coords and "lon" in ds.coords
    assert "scale_factor" not in ds["pr"].encoding or ds["pr"].encoding.get("scale_factor") is None
    bounds = "climatology_bnds" if climatology else "time_bnds"
    assert bounds in ds
    if per == "season" and not climatology:
        assert any(w.startswith("DJF 1999/2000 has data for 60 of its 91 days") for w in answer["warnings"])


def test_area_means_like_xarray(site, days):
    url, data, _ = site
    ref = reference(data, "days", "tas", "pr")
    w = area_weights(ref.lat, ref.lon)
    expected = ref.weighted(w).mean(("lat", "lon"))
    _, answer = compute(url, aggregate=days["id"], variables=["tas", "pr"], area=True)
    ds = opened(url, answer)
    for var in ("tas", "pr"):
        assert ds[var].dims == ("time",)
        close(ds[var].values, expected[var].values, rtol=1e-6)
    assert "lat" not in ds and len(answer["dates"]) == 731
    assert "area: mean" in ds["tas"].attrs["cell_methods"]

    # Both: the monthly mean of each step's area mean.
    _, answer = compute(url, aggregate=days["id"], variables=["tas"], area=True, time="month")
    ds = opened(url, answer)
    close(ds["tas"].values, expected["tas"].resample(time="MS").mean().values, rtol=1e-6)


def test_rotated_grids_and_other_calendars(site):
    url, data, _ = site
    ready = join(url, patterns=[f"{data}/rotated/*/*.nc"])
    assert ready["status"] == "ready", ready
    offer = {v["name"]: v for v in ready["compute"]["variables"]}
    assert "rotated" in offer["tas"]["area"], offer
    assert ready["compute"]["time"]["calendar"] == "360_day"
    ref = reference(data, "rotated", "tas")
    _, answer = compute(url, aggregate=ready["id"], variables=["tas"], time="month", climatology=True)
    ds = opened(url, answer)
    close(ds["tas"].values, ref["tas"].groupby("time.month").mean().values, rtol=1e-5)
    # Gridlook needs the rotated grid: its coordinates and mapping come along.
    for name in ("rlat", "rlon", "lat", "lon", "rotated_pole"):
        assert name in ds.variables, name
    assert ds["tas"].attrs["grid_mapping"] == "rotated_pole"

    _, answer = compute(url, aggregate=ready["id"], variables=["tas"], area=True, time="year")
    ds = opened(url, answer)
    w = area_weights(ref.rlat, ref.rlon)
    expected = ref["tas"].weighted(w).mean(("rlat", "rlon")).groupby("time.year").mean()
    close(ds["tas"].values, expected.values, rtol=1e-6)
    assert "rotated_pole" not in ds.variables and "grid_mapping" not in ds["tas"].attrs


def test_steps_weigh_by_their_length(site):
    url, data, _ = site
    ready = join(url, patterns=[f"{data}/months/*/*.nc"])
    ref = reference(data, "months", "tas")
    days = (ref.time_bnds[:, 1] - ref.time_bnds[:, 0]) / np.timedelta64(1, "D")
    expected = (ref.tas * days).groupby("time.year").sum() / days.groupby("time.year").sum()
    _, answer = compute(url, aggregate=ready["id"], variables=["tas"], time="year")
    ds = opened(url, answer)
    close(ds["tas"].values, expected.values, rtol=1e-6)
    # Not the plain mean of the twelve months.
    assert not np.allclose(ds["tas"].values, ref.tas.groupby("time.year").mean().values, rtol=1e-7)


def test_ranges(site, days):
    url, data, _ = site
    ref = reference(data, "days", "tas")
    _, answer = compute(url, aggregate=days["id"], variables=["tas"], time="all",
                        range=["2000-03", "2001-02"])
    ds = opened(url, answer)
    expected = ref.tas.sel(time=slice("2000-03-01", "2001-02-28T23:59")).mean("time")
    close(ds["tas"].values[0], expected.values, rtol=1e-6)
    assert "(365 of 731 steps)" in answer["description"]
    status, answer = compute(url, aggregate=days["id"], variables=["tas"], time="all",
                             range=["1990", "1991"], expect=(400,))
    assert "the data runs from 2000-01-01" in answer["errors"][0]["reason"], answer


def test_single_files_and_who_may_read(site):
    url, data, _ = site
    # A file under the public prefix: its mean is public too.
    path = f"{data}/pub/tas_2000.nc"
    _, answer = compute(url, path=path, variables=["tas"], time="month")
    assert answer["status"] == "ready", answer
    ds = xr.open_zarr(f"{url}/a/-/python/{answer['store']}", consolidated=True)
    ref = xr.open_dataset(path).load()
    close(ds.tas.values, ref.tas.resample(time="MS").mean().values, rtol=1e-5)
    # One of private files needs the token, or a signed link.
    status, _, _ = call(f"{url}/a/-/python/{days_id(url, data)}.zarr/.zmetadata", token="-")
    assert status == 401
    _, answer = compute(url, path=f"{data}/days/tas/tas_2000.nc", variables=["tas"], time="all")
    status, _, link = call(f"{url}/api/links", {"aggregate": answer["id"]})
    assert status == 200, link
    ds = xr.open_zarr(url + link["python"], consolidated=True)
    assert ds.tas.shape == (1, 12, 24)
    # What a file offers, for the page.
    status, _, offer = call(f"{url}/api/computed/offer?path={path}")
    assert status == 200 and offer["variables"][0]["name"] == "tas", offer


def days_id(url, data):
    return join(url, patterns=[f"{data}/days/*/*.nc"])["id"]


def test_requests_are_checked(site, days):
    url, data, _ = site
    agg = days["id"]
    cases = [
        ({"variables": ["nope"], "time": "all"}, "nope: no such variable"),
        ({"variables": ["tas"], "time": "year", "climatology": True}, "climatology is for months or seasons"),
        ({"variables": ["tas"]}, "over time, over area, or both"),
    ]
    for body, why in cases:
        status, answer = compute(url, aggregate=agg, expect=(400,), **body)
        assert any(why in e["reason"] for e in answer["errors"]), answer
    status, _, text = call(f"{url}/api/computed", {"aggregate": agg, "variables": ["tas"], "time": "weekly"})
    assert status == 400 and "month" in text
    status, _, text = call(f"{url}/api/computed", {"aggregate": agg, "variables": ["tas"], "time": "all",
                                                   "stat": "max"})
    assert status == 400 and "only `mean`" in text
    status, answer = compute(url, path=f"{data}/projected/tas.nc", variables=["tas"], area=True, expect=(400,))
    assert "projected grid" in answer["errors"][0]["reason"], answer
    status, _, _ = call(f"{url}/api/computed", {"aggregate": "0" * 32, "variables": ["tas"], "time": "all"})
    assert status == 404
    status, _, _ = call(f"{url}/api/computed/{'0' * 32}")
    assert status == 404
    # The same request gives the same id, without computing again.
    status, _, first = call(f"{url}/api/computed", {"aggregate": agg, "variables": ["pr", "tas"], "time": "all"})
    status, _, again = call(f"{url}/api/computed", {"aggregate": agg, "variables": ["tas", "pr"], "time": "all"})
    assert first["id"] == again["id"] and status == 200


def test_changed_inputs_compute_again(site, tmp_path):
    url, data, base = site
    work = data / "copy"
    work.mkdir()
    shutil.copy(f"{data}/pub/tas_2000.nc", work / "tas.nc")
    _, answer = compute(url, path=str(work / "tas.nc"), variables=["tas"], time="all")
    status, _, again = call(f"{url}/api/computed", {"path": str(work / "tas.nc"), "variables": ["tas"],
                                                    "time": "all"})
    assert status == 200 and again["status"] == "ready"
    os.utime(work / "tas.nc", (1, 1))
    status, _, again = call(f"{url}/api/computed", {"path": str(work / "tas.nc"), "variables": ["tas"],
                                                    "time": "all"})
    assert status == 201 and again["id"] == answer["id"], again


def test_too_much_to_read(tmp_path):
    data = tmp_path / "data"
    subprocess.run([sys.executable, str(HERE / "make_computed.py"), str(data)], check=True)
    config = write_config(tmp_path / "gateway.toml", f"""
token = "{TOKEN}"
dirs = ["data"]

[aggregates]
dir = "joined"
compute_max_gb = 0.000001
""")
    proc, url = _start(gateway_binary(), [], ["--config", str(config)])
    try:
        status, _, text = call(f"{url}/api/computed", {"path": f"{data}/pub/tas_2000.nc",
                                                       "variables": ["tas"], "time": "all"})
        assert status == 413 and "compute_max_gb" in text, text
    finally:
        proc.terminate()
        proc.wait(timeout=10)


@pytest.mark.skipif(CDO is None, reason="cdo is not installed")
@pytest.mark.parametrize("ours, operator, layout", [
    ({"time": "month"}, ["-monmean"], "days"),
    ({"time": "season"}, ["-seasmean"], "days"),
    ({"time": "month", "climatology": True}, ["-ymonmean"], "days"),
    ({"time": "year"}, ["-yearmonmean"], "months"),
    ({"area": True}, ["-fldmean"], "days"),
    ({"area": True, "time": "year"}, ["-yearmean", "-fldmean"], "days"),
])
def test_like_cdo(site, tmp_path, ours, operator, layout):
    url, data, _ = site
    ready = join(url, patterns=[f"{data}/{layout}/tas/*.nc"])
    _, answer = compute(url, aggregate=ready["id"], variables=["tas"], **ours)
    ds = opened(url, answer)
    out = tmp_path / "cdo.nc"
    subprocess.run([CDO, "-s", "-O", *operator, "-mergetime", *files(data, layout, "tas"), str(out)],
                   check=True)
    expected = xr.open_dataset(out).tas.squeeze().values
    # CDO takes cell edges as great circles, so its cell areas on this
    # coarse (15 degree) grid differ by up to 1% from the exact areas
    # between parallels; their area means differ in the fourth digit. On a
    # 1 degree grid the difference is a few in a million.
    rtol = 5e-4 if ours.get("area") else 2e-6
    close(ds.tas.squeeze().values, expected, rtol=rtol, atol=1e-4)
