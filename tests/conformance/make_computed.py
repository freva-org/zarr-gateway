"""Files to compute means of, for test_computed.py: make_computed.py OUT_DIR.

days/     tas and pr, daily, 2000 and 2001, a file per year and variable,
          standard calendar, time bounds; tas zlib-chunked (1, 6, 12) with
          missing cells (_FillValue 1e20), pr packed int16 with missing
          values on some days
rotated/  tas on a rotated grid as CORDEX writes it (rlat, rlon,
          rotated_pole, 2D lat and lon), daily, 360_day calendar
months/   tas, monthly, 2000 and 2001, standard calendar, time bounds
projected/ tas on projected x/y, which has no area weights
pub/      tas, daily, 2000, under the public prefix
"""

import os
import sys

import numpy as np
import pandas as pd
import xarray as xr

out = sys.argv[1]
rng = np.random.default_rng(11)
LAT = np.arange(-82.5, 90, 15.0)  # 12
LON = np.arange(7.5, 360, 15.0)  # 24


def save(ds, path, encoding):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    ds.to_netcdf(path, encoding=encoding)


def daily(year, calendar="standard"):
    if calendar == "standard":
        t = pd.date_range(f"{year}-01-01 12:00", f"{year}-12-31 12:00", freq="D")
        lo = (t - pd.Timedelta(hours=12)).values
        hi = (t + pd.Timedelta(hours=12)).values
        return t.values, np.stack([lo, hi], 1)
    t = xr.date_range(f"{year}-01-01 12:00", f"{year}-12-30 12:00", freq="D", calendar=calendar,
                      use_cftime=True)
    lo = [x - pd.Timedelta(hours=12) for x in t]
    hi = [x + pd.Timedelta(hours=12) for x in t]
    return np.array(t), np.stack([lo, hi], 1)


def field(n, base, spread):
    lat = np.cos(np.deg2rad(LAT))[None, :, None]
    return (base + spread * lat + rng.normal(0, 1, (n, LAT.size, LON.size))).astype("f4")


def with_time(ds, t, bounds, units, calendar):
    ds = ds.assign_coords(time=("time", t, {"standard_name": "time", "bounds": "time_bnds"}))
    ds["time_bnds"] = (("time", "bnds"), bounds)
    enc = {"time": {"units": units, "calendar": calendar, "dtype": "f8"},
           "time_bnds": {"units": units, "calendar": calendar, "dtype": "f8"}}
    return ds, enc


coords = {"lat": ("lat", LAT, {"standard_name": "latitude", "units": "degrees_north"}),
          "lon": ("lon", LON, {"standard_name": "longitude", "units": "degrees_east"})}

for year in (2000, 2001):
    t, b = daily(year)
    n = len(t)
    tas = field(n, 250.0, 50.0)
    tas[: n // 3, :2, :5] = np.nan  # missing cells for a third of the year
    ds = xr.Dataset({"tas": (("time", "lat", "lon"), tas, {"units": "K", "standard_name": "air_temperature"})},
                    coords=coords, attrs={"source": "test"})
    ds, enc = with_time(ds, t, b, "days since 1949-12-01", "standard")
    enc["tas"] = {"zlib": True, "chunksizes": (1, 6, 12), "_FillValue": 1e20}
    save(ds, f"{out}/days/tas/tas_{year}.nc", enc)

    pr = np.abs(field(n, 2.0, 3.0))
    pr[::17, 4:6, :] = np.nan  # missing rows on some days
    ds = xr.Dataset({"pr": (("time", "lat", "lon"), pr, {"units": "mm/day"})}, coords=coords,
                    attrs={"source": "test"})
    ds, enc = with_time(ds, t, b, "days since 1949-12-01", "standard")
    enc["pr"] = {"dtype": "i2", "scale_factor": 0.001, "_FillValue": -32767}
    save(ds, f"{out}/days/pr/pr_{year}.nc", enc)

    if year == 2000:
        ds = xr.Dataset({"tas": (("time", "lat", "lon"), field(n, 280.0, 10.0), {"units": "K"})},
                        coords=coords)
        ds, enc = with_time(ds, t, b, "days since 2000-01-01", "standard")
        save(ds, f"{out}/pub/tas_{year}.nc", enc)

    # Rotated: rlat/rlon in degrees on a rotated sphere, 2D lat/lon beside.
    t, b = daily(year, "360_day")
    n = len(t)
    rlat = np.linspace(-20, 20, 9)
    rlon = np.linspace(-30, 30, 13)
    ds = xr.Dataset(
        {"tas": (("time", "rlat", "rlon"), (260 + rng.normal(0, 5, (n, 9, 13))).astype("f4"),
                 {"units": "K", "grid_mapping": "rotated_pole", "coordinates": "lat lon"})},
        coords={
            "rlat": ("rlat", rlat, {"standard_name": "grid_latitude", "units": "degrees"}),
            "rlon": ("rlon", rlon, {"standard_name": "grid_longitude", "units": "degrees"}),
            "lat": (("rlat", "rlon"), 50 + rlat[:, None] + 0 * rlon, {"standard_name": "latitude", "units": "degrees_north"}),
            "lon": (("rlat", "rlon"), 10 + rlon[None, :] + 0 * rlat[:, None], {"standard_name": "longitude", "units": "degrees_east"}),
        },
    )
    ds["rotated_pole"] = ((), np.int32(0), {"grid_mapping_name": "rotated_latitude_longitude",
                                             "grid_north_pole_latitude": 39.25,
                                             "grid_north_pole_longitude": -162.0})
    ds, enc = with_time(ds, t, b, "days since 1949-12-01", "360_day")
    save(ds, f"{out}/rotated/tas/tas_{year}.nc", enc)

    # Monthly, with bounds: months differ in length.
    starts = pd.date_range(f"{year}-01-01", periods=13, freq="MS")
    b = np.stack([starts[:-1].values, starts[1:].values], 1)
    t = (starts[:-1] + (starts[1:] - starts[:-1]) / 2).values
    ds = xr.Dataset({"tas": (("time", "lat", "lon"), field(12, 270.0, 30.0), {"units": "K"})},
                    coords=coords)
    ds, enc = with_time(ds, t, b, "days since 1949-12-01", "standard")
    save(ds, f"{out}/months/tas/tas_{year}.nc", enc)

t, b = daily(2000)
ds = xr.Dataset(
    {"tas": (("time", "y", "x"), (270 + rng.normal(0, 1, (len(t), 4, 5))).astype("f4"), {"units": "K"})},
    coords={"y": ("y", np.arange(4) * 1000.0, {"standard_name": "projection_y_coordinate", "units": "m"}),
            "x": ("x", np.arange(5) * 1000.0, {"standard_name": "projection_x_coordinate", "units": "m"})},
)
ds, enc = with_time(ds, t, b, "days since 2000-01-01", "standard")
save(ds, f"{out}/projected/tas.nc", enc)
