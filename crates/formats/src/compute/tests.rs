//! Tests of computed datasets: grouping, weights, and whole computations
//! read back through the stored document.

use std::sync::Arc;

use serde_json::{Value, json};
use zarr_gateway_core::{ArraySource, Chunk, Encoding};

use super::*;
use crate::Allow;
use crate::aggregate::data::from_f64s;

/// An array held in memory, uncompressed.
struct Mem {
    data: Vec<u8>,
    shape: Vec<u64>,
    chunks: Vec<u64>,
    size: usize,
}

impl ArraySource for Mem {
    fn native_encoding(&self) -> Option<Encoding> {
        Some(Encoding::raw())
    }

    fn fetch(&self, idx: &[u64], _prefer_native: bool) -> Result<Chunk> {
        let origin: Vec<u64> = idx.iter().zip(&self.chunks).map(|(i, c)| i * c).collect();
        let count: Vec<u64> = origin
            .iter()
            .zip(&self.shape)
            .zip(&self.chunks)
            .map(|((o, s), c)| (*c).min(s - o))
            .collect();
        let mut chunk = vec![0u8; self.chunks.iter().product::<u64>() as usize * self.size];
        let zeros = vec![0; idx.len()];
        copy_box(
            &self.data,
            &self.shape,
            &origin,
            &mut chunk,
            &self.chunks,
            &zeros,
            &count,
            self.size,
        );
        Ok(Chunk::Native(chunk))
    }

    fn describe(&self) -> String {
        "memory".into()
    }
}

#[allow(clippy::too_many_arguments)]
fn array(
    name: &str,
    dims: &[&str],
    shape: &[u64],
    chunks: &[u64],
    dtype: DType,
    fill: FillValue,
    values: &[f64],
    attrs: Value,
) -> Array {
    assert_eq!(values.len() as u64, shape.iter().product::<u64>(), "{name}");
    Array {
        name: name.into(),
        dims: dims.iter().map(|d| d.to_string()).collect(),
        shape: shape.to_vec(),
        chunks: chunks.to_vec(),
        dtype,
        fill_value: fill,
        attrs: attrs.as_object().cloned().unwrap_or_default(),
        source: Arc::new(Mem {
            data: from_f64s(values, &dtype),
            shape: shape.to_vec(),
            chunks: chunks.to_vec(),
            size: dtype.size,
        }),
    }
}

fn f8() -> DType {
    DType::f8_le()
}

fn coord(name: &str, values: &[f64], attrs: Value) -> Array {
    let n = values.len() as u64;
    array(
        name,
        &[name],
        &[n],
        &[n],
        f8(),
        FillValue::Null,
        values,
        attrs,
    )
}

/// Daily steps at noon for `days` days from 2000-01-01, in `calendar`, with
/// bounds from midnight to midnight.
fn daily(days: usize, calendar: &str) -> (Array, Array) {
    let t: Vec<f64> = (0..days).map(|i| i as f64 + 0.5).collect();
    let b: Vec<f64> = (0..days).flat_map(|i| [i as f64, i as f64 + 1.0]).collect();
    let time = coord(
        "time",
        &t,
        json!({"units": "days since 2000-01-01", "calendar": calendar, "bounds": "time_bnds", "standard_name": "time"}),
    );
    let bounds = array(
        "time_bnds",
        &["time", "bnds"],
        &[days as u64, 2],
        &[days as u64, 2],
        f8(),
        FillValue::Null,
        &b,
        json!({}),
    );
    (time, bounds)
}

/// lat (3) × lon (4) covering the sphere: areas 0.5, 1, 0.5 (in sin lat)
/// times 90 degrees each.
fn grid(rotated: bool) -> (Array, Array) {
    let (lat, lon) = if rotated {
        (
            json!({"standard_name": "grid_latitude", "units": "degrees"}),
            json!({"standard_name": "grid_longitude", "units": "degrees"}),
        )
    } else {
        (
            json!({"standard_name": "latitude", "units": "degrees_north"}),
            json!({"standard_name": "longitude", "units": "degrees_east"}),
        )
    };
    (
        coord("lat", &[-60.0, 0.0, 60.0], lat),
        coord("lon", &[45.0, 135.0, 225.0, 315.0], lon),
    )
}

fn dataset(arrays: Vec<Array>) -> Dataset {
    let mut d = Dataset {
        format: "test".into(),
        ..Default::default()
    };
    for a in arrays {
        d.arrays.insert(a.name.clone(), a);
    }
    d
}

fn request(vars: &[&str], time: Option<Per>, climatology: bool, area: bool) -> Request {
    Request {
        variables: vars.iter().map(|v| v.to_string()).collect(),
        time,
        climatology,
        area,
        range: None,
    }
}

/// Run `request` on `ds` into a temporary directory and open the result.
fn run(ds: &Dataset, request: &Request) -> (Aggregate, Dataset, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("x.data");
    let plan = plan(ds, request).unwrap_or_else(|p| panic!("{p:?}"));
    let mut steps = 0;
    let doc = compute(&plan, Vec::new(), "test".into(), &data, 3, &mut |n| {
        steps += n
    })
    .unwrap();
    assert_eq!(steps, plan.steps);
    let doc = Aggregate::from_json(&doc.to_json()).unwrap();
    let opened = doc.open_stored(Allow::all(), &data).unwrap();
    (doc, opened, dir)
}

fn values(ds: &Dataset, name: &str) -> Vec<f64> {
    let a = &ds.arrays[name];
    to_f64s(&read_array(a).unwrap(), &a.dtype.to_little()).unwrap()
}

#[test]
fn months_seasons_and_climatologies() {
    // Two years of days in the noleap calendar.
    let units = TimeUnits::parse("days since 2000-01-01", Calendar::NoLeap).unwrap();
    let t: Vec<f64> = (0..730).map(|i| i as f64 + 0.5).collect();
    let b: Vec<[f64; 2]> = (0..730).map(|i| [i as f64, i as f64 + 1.0]).collect();

    let g = groups::group(Per::Month, false, &units, &t, Some(&b)).unwrap();
    assert_eq!(g.len(), 24);
    assert!(g.warnings.is_empty(), "{:?}", g.warnings);
    // January 2000: days 0..31, its middle at 15.5.
    assert_eq!(g.bounds[0], [0.0, 31.0]);
    assert_eq!(g.time[0], 15.5);
    assert_eq!(g.of_step[30], 0);
    assert_eq!(g.of_step[31], 1);
    assert_eq!(g.weights[0], 86400.0);

    let c = groups::group(Per::Month, true, &units, &t, Some(&b)).unwrap();
    assert_eq!(c.len(), 12);
    assert_eq!(c.labels[0], "Jan");
    assert_eq!(c.of_step[365], 0); // January of the second year
    assert_eq!(c.bounds[0], [0.0, 396.0]); // first to last January
    assert_eq!(c.time[1], 31.0 + 14.0); // the middle of February 2000

    // Seasons: Jan and Feb 2000 are an incomplete DJF; December 2001 is
    // the start of the next one.
    let s = groups::group(Per::Season, false, &units, &t, Some(&b)).unwrap();
    assert_eq!(s.len(), 9);
    assert_eq!(s.of_step[58], 0); // 28 February
    assert_eq!(s.of_step[59], 1); // 1 March
    assert_eq!(s.of_step[334], 4); // 1 December 2000: DJF 2000/2001
    assert_eq!(s.of_step[365 + 31], 4); // 1 February 2001: the same
    assert!(
        s.warnings[0].starts_with("DJF 1999/2000 has data for 59 of its 90 days"),
        "{:?}",
        s.warnings
    );
    assert!(
        s.warnings[1].starts_with("DJF 2001/2002 has data for 31 of its 90 days"),
        "{:?}",
        s.warnings
    );

    let y = groups::group(Per::Season, true, &units, &t, Some(&b)).unwrap();
    assert_eq!(y.labels, ["DJF", "MAM", "JJA", "SON"]);

    assert!(groups::group(Per::Year, true, &units, &t, Some(&b)).is_err());
    let months = TimeUnits::parse("months since 2000-01-01", Calendar::Standard).unwrap();
    assert!(groups::group(Per::Year, false, &months, &[0.0, 1.0], None).is_err());
    assert!(groups::group(Per::Year, false, &units, &[1.0, 0.0], None).is_err());
}

#[test]
fn steps_weigh_by_their_length() {
    // Monthly steps of a standard year: a yearly mean weights by days.
    let units = TimeUnits::parse("days since 2001-01-01", Calendar::Standard).unwrap();
    let starts: Vec<f64> = (1..=13)
        .map(|m| {
            let (y, m) = if m == 13 { (2002, 1) } else { (2001, m) };
            Calendar::Standard.day_number(y, m, 1).unwrap() as f64
                - Calendar::Standard.day_number(2001, 1, 1).unwrap() as f64
        })
        .collect();
    let b: Vec<[f64; 2]> = starts.windows(2).map(|w| [w[0], w[1]]).collect();
    let t: Vec<f64> = b.iter().map(|[a, z]| (a + z) / 2.0).collect();
    let g = groups::group(Per::Year, false, &units, &t, Some(&b)).unwrap();
    assert_eq!(g.len(), 1);
    assert_eq!(g.weights[1], 28.0 * 86400.0);
    assert_eq!(g.weights[0], 31.0 * 86400.0);
    assert!(g.warnings.is_empty(), "{:?}", g.warnings);
}

#[test]
fn area_weights() {
    for rotated in [false, true] {
        let (lat, lon) = grid(rotated);
        let v = array(
            "v",
            &["lat", "lon"],
            &[3, 4],
            &[3, 4],
            f8(),
            FillValue::Null,
            &[0.0; 12],
            json!({}),
        );
        let ds = dataset(vec![lat, lon, v]);
        let d = weights::detect(&ds, &ds.arrays["v"]).unwrap();
        assert_eq!(d.dims, ["lat", "lon"]);
        let w = weights::weights(&ds, &ds.arrays["v"], &d).unwrap();
        // The whole sphere: 2 (in sin lat) times 360 degrees.
        assert!((w.iter().sum::<f64>() - 720.0).abs() < 1e-9);
        assert!(
            (w[0] - 45.0).abs() < 1e-9 && (w[4] - 90.0).abs() < 1e-9,
            "{w:?}"
        );
        assert!(d.describe(&ds).contains("halfway"), "{}", d.describe(&ds));
    }

    // A cell-area variable wins; one not in the dataset is named.
    let (lat, lon) = grid(false);
    let area = array(
        "areacella",
        &["lat", "lon"],
        &[3, 4],
        &[3, 4],
        f8(),
        FillValue::Null,
        &[1.0; 12],
        json!({}),
    );
    let v = array(
        "v",
        &["lat", "lon"],
        &[3, 4],
        &[3, 4],
        f8(),
        FillValue::Null,
        &[0.0; 12],
        json!({"cell_measures": "area: areacella"}),
    );
    let ds = dataset(vec![lat, lon, area, v]);
    let d = weights::detect(&ds, &ds.arrays["v"]).unwrap();
    assert_eq!(d.how, weights::How::Measure("areacella".into()));

    let x = coord(
        "x",
        &[0.0, 1000.0],
        json!({"standard_name": "projection_x_coordinate", "units": "m"}),
    );
    let y = coord(
        "y",
        &[0.0, 1000.0],
        json!({"standard_name": "projection_y_coordinate", "units": "m"}),
    );
    let v = array(
        "v",
        &["y", "x"],
        &[2, 2],
        &[2, 2],
        f8(),
        FillValue::Null,
        &[0.0; 4],
        json!({"cell_measures": "area: areacella"}),
    );
    let ds = dataset(vec![x, y, v]);
    let e = weights::detect(&ds, &ds.arrays["v"]).unwrap_err();
    assert!(e.contains("projected") && e.contains("areacella"), "{e}");

    // HEALPix: every cell the same.
    let crs = array(
        "crs",
        &[],
        &[],
        &[],
        f8(),
        FillValue::Null,
        &[0.0],
        json!({"grid_mapping_name": "healpix"}),
    );
    let v = array(
        "v",
        &["cell"],
        &[12],
        &[12],
        f8(),
        FillValue::Null,
        &[0.0; 12],
        json!({"grid_mapping": "crs"}),
    );
    let ds = dataset(vec![crs, v]);
    let d = weights::detect(&ds, &ds.arrays["v"]).unwrap();
    assert_eq!(d.how, weights::How::Equal);
    assert_eq!(
        weights::weights(&ds, &ds.arrays["v"], &d).unwrap(),
        vec![1.0; 12]
    );
}

/// `v(time, lat, lon)` over `days` days, value = day + cell / 100, with
/// cell 0 missing on day 0 and packed as int16 when `packed`.
fn sample(days: usize, packed: bool) -> Dataset {
    let (time, bounds) = daily(days, "noleap");
    let (lat, lon) = grid(false);
    let mut values = Vec::new();
    for d in 0..days {
        for c in 0..12 {
            values.push(if d == 0 && c == 0 {
                -999.0
            } else {
                d as f64 + c as f64 / 100.0
            });
        }
    }
    let shape = [days as u64, 3, 4];
    let v = if packed {
        let packed: Vec<f64> = values
            .iter()
            .map(|v| {
                if *v == -999.0 {
                    -32768.0
                } else {
                    (v * 100.0).round()
                }
            })
            .collect();
        array(
            "v",
            &["time", "lat", "lon"],
            &shape,
            &[7, 3, 4],
            DType::new(Kind::Int, 2, ByteOrder::Little),
            FillValue::Int(-32768),
            &packed,
            json!({"scale_factor": 0.01, "units": "K", "coordinates": "height"}),
        )
    } else {
        array(
            "v",
            &["time", "lat", "lon"],
            &shape,
            &[7, 3, 4],
            f8(),
            FillValue::Null,
            &values,
            json!({"missing_value": -999.0, "units": "K", "coordinates": "height", "cell_methods": "time: point"}),
        )
    };
    let height = array(
        "height",
        &[],
        &[],
        &[],
        f8(),
        FillValue::Null,
        &[2.0],
        json!({"units": "m"}),
    );
    let mut ds = dataset(vec![time, bounds, lat, lon, height, v]);
    ds.attrs.insert("source".into(), json!("test"));
    ds
}

#[test]
fn monthly_means_of_days() {
    for packed in [false, true] {
        let ds = sample(59, packed); // January and February
        let (doc, out, _dir) = run(&ds, &request(&["v"], Some(Per::Month), false, false));
        let v = &out.arrays["v"];
        assert_eq!(v.dims, ["time", "lat", "lon"]);
        assert_eq!(v.shape, [2, 3, 4]);
        assert_eq!(
            v.dtype,
            if packed {
                DType::f4_le()
            } else {
                DType::f8_le()
            }
        );
        let got = values(&out, "v");
        // January: days 0..31; cell 1: mean of d + 0.01.
        assert!((got[1] - (15.0 + 0.01)).abs() < 1e-5, "{}", got[1]);
        // Cell 0 misses day 0: the mean of days 1 to 30.
        assert!((got[0] - 15.5).abs() < 1e-5, "{}", got[0]);
        // February: days 31..59.
        assert!((got[12 + 1] - (44.5 + 0.01)).abs() < 1e-5);
        assert_eq!(values(&out, "time"), vec![15.5, 31.0 + 14.0]);
        assert_eq!(values(&out, "time_bnds"), vec![0.0, 31.0, 31.0, 59.0]);
        assert_eq!(out.arrays["time"].attrs["bounds"], "time_bnds");
        assert_eq!(out.arrays["time"].attrs["calendar"], "noleap");
        let methods = if packed {
            "time: mean"
        } else {
            "time: point time: mean"
        };
        assert_eq!(v.attrs["cell_methods"], methods);
        assert!(!v.attrs.contains_key("missing_value") && !v.attrs.contains_key("scale_factor"));
        assert_eq!(v.attrs["coordinates"], "height");
        assert!(out.arrays.contains_key("height") && out.arrays.contains_key("lat"));
        let c = doc.computed.unwrap();
        assert_eq!(c.dates, ["2000-01-16 12:00:00", "2000-02-15"]);
        assert!(
            c.description.starts_with("mean over time per month"),
            "{}",
            c.description
        );
        assert!(
            out.attrs["history"]
                .as_str()
                .unwrap()
                .contains("zarr-gateway: mean over time")
        );
    }
}

#[test]
fn area_means_and_climatologies() {
    let ds = sample(730, false);
    // Area mean of every step: day + the weighted mean of cell / 100.
    let (_, out, _dir) = run(&ds, &request(&["v"], None, false, true));
    let v = &out.arrays["v"];
    assert_eq!(v.dims, ["time"]);
    assert_eq!(v.shape, [730]);
    let w = [
        45.0, 45.0, 45.0, 45.0, 90.0, 90.0, 90.0, 90.0, 45.0, 45.0, 45.0, 45.0,
    ];
    let mean = |skip0: bool| {
        let (mut s, mut sw) = (0.0, 0.0);
        for (c, wc) in w.iter().enumerate() {
            if !(skip0 && c == 0) {
                s += c as f64 / 100.0 * wc;
                sw += wc;
            }
        }
        s / sw
    };
    let got = values(&out, "v");
    assert!(
        (got[0] - mean(true)).abs() < 1e-12,
        "{} {}",
        got[0],
        mean(true)
    );
    assert!((got[5] - (5.0 + mean(false))).abs() < 1e-12);
    assert!(!out.arrays.contains_key("lat") && out.arrays.contains_key("height"));
    assert_eq!(v.attrs["cell_methods"], "time: point area: mean");

    // Both: monthly climatology of the area means.
    let (doc, out, _dir) = run(&ds, &request(&["v"], Some(Per::Month), true, true));
    let got = values(&out, "v");
    assert_eq!(got.len(), 12);
    // January: days 0..31 and 365..396, all with the full area mean but day 0.
    let jan: f64 = (0..31)
        .chain(365..396)
        .map(|d| d as f64 + mean(d == 0))
        .sum::<f64>()
        / 62.0;
    assert!((got[0] - jan).abs() < 1e-9, "{} {jan}", got[0]);
    assert_eq!(out.arrays["time"].attrs["climatology"], "climatology_bnds");
    assert_eq!(values(&out, "climatology_bnds")[..2], [0.0, 396.0]);
    assert_eq!(doc.computed.unwrap().labels.len(), 12);
    assert_eq!(
        out.arrays["v"].attrs["cell_methods"],
        "time: point area: mean time: mean within years time: mean over years"
    );
}

#[test]
fn ranges_select_steps() {
    let ds = sample(730, false);
    let mut r = request(&["v"], Some(Per::All), false, false);
    r.range = Some([Some("2000-03".into()), Some("2000-03".into())]);
    let (doc, out, _dir) = run(&ds, &r);
    let got = values(&out, "v");
    // March 2000 (noleap): days 59..90.
    assert!((got[1] - (74.0 + 0.01)).abs() < 1e-9, "{}", got[1]);
    assert_eq!(values(&out, "time_bnds"), vec![59.0, 90.0]);
    assert!(
        doc.computed
            .unwrap()
            .description
            .contains("(31 of 730 steps)")
    );

    r.range = Some([Some("2001-12-31".into()), None]);
    let p = plan(&ds, &r).unwrap();
    assert_eq!(p.steps, 1);
    r.range = Some([Some("2005".into()), None]);
    let e = plan(&ds, &r).err().unwrap();
    assert!(
        e[0].contains("the data runs from 2000-01-01 12:00:00"),
        "{e:?}"
    );
    r.range = Some([Some("spring".into()), None]);
    assert!(plan(&ds, &r).err().unwrap()[0].contains("cannot read the date"));
}

#[test]
fn requests_are_checked() {
    let ds = sample(31, false);
    let problems = plan(&ds, &request(&["nope", "lat"], None, false, false))
        .err()
        .unwrap();
    assert!(
        problems.iter().any(|p| p.contains("over time, over area")),
        "{problems:?}"
    );
    let problems = plan(&ds, &request(&["nope"], Some(Per::All), false, false))
        .err()
        .unwrap();
    assert_eq!(problems, ["nope: no such variable"]);
    let problems = plan(&ds, &request(&["v"], Some(Per::Year), true, false))
        .err()
        .unwrap();
    assert!(
        problems[0].contains("climatology is for months or seasons"),
        "{problems:?}"
    );
    let problems = plan(&ds, &request(&["height"], Some(Per::All), false, false))
        .err()
        .unwrap();
    assert!(problems[0].contains("a single value"), "{problems:?}");

    // What the page is offered.
    let offer = offer(&ds);
    assert_eq!(offer.variables.len(), 1);
    assert_eq!(offer.variables[0].name, "v");
    assert!(offer.variables[0].time);
    assert!(offer.variables[0].area.is_some());
    let time = offer.time.unwrap();
    assert_eq!((time.steps, time.calendar.as_str()), (31, "noleap"));
    assert_eq!(time.step_seconds, 86400.0);
    assert_eq!(time.first, "2000-01-01 12:00:00");
}
