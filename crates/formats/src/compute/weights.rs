//! Area weights: how much of the sphere each grid cell covers, for means
//! over the horizontal.
//!
//! In order of preference:
//! - a cell-area variable named by `cell_measures` ("area: areacella") and
//!   present in the dataset, used as it is;
//! - HEALPix (a grid mapping named `healpix`): every cell the same;
//! - one-dimensional latitude and longitude, plain or rotated: the area
//!   between the cell bounds, (sin lat₂ − sin lat₁) · (lon₂ − lon₁), with
//!   bounds halfway between the points when the file has none. A rotated
//!   pole moves the grid on the sphere without changing its cells' areas,
//!   so rotated coordinates work the same way. On Gaussian grids, bounds
//!   halfway between the points come close to Gaussian weights but are not
//!   the same.
//!
//! Anything else (two-dimensional latitude and longitude, projected x/y,
//! unstructured and reduced Gaussian grids) needs a cell-area variable.

use serde_json::Value;
use zarr_gateway_core::{Array, Dataset, FillValue, Kind};

use crate::aggregate::data::{read_array, to_f64s};
use crate::aggregate::grid_mapping_names;

/// Where the weights of a variable come from.
#[derive(Clone, Debug, PartialEq)]
pub struct Detected {
    /// The variable's last dimensions, which the weights span.
    pub dims: Vec<String>,
    pub how: How,
}

#[derive(Clone, Debug, PartialEq)]
pub enum How {
    /// A cell-area variable.
    Measure(String),
    /// Every cell the same (HEALPix).
    Equal,
    /// One-dimensional latitude and longitude coordinates, in the order of
    /// the variable's dimensions.
    LatLon {
        lat: String,
        lon: String,
        lat_first: bool,
        rotated: bool,
    },
}

impl Detected {
    /// In words, for the status and the page.
    pub fn describe(&self, dataset: &Dataset) -> String {
        match &self.how {
            How::Measure(name) => format!("cell areas from {name}"),
            How::Equal => "equal-area cells (HEALPix)".to_string(),
            How::LatLon {
                lat, lon, rotated, ..
            } => {
                let has_bounds = |name: &str| {
                    dataset
                        .arrays
                        .get(name)
                        .and_then(|a| a.attrs.get("bounds"))
                        .and_then(Value::as_str)
                        .is_some_and(|b| dataset.arrays.contains_key(b))
                };
                let grid = if *rotated { " (a rotated grid)" } else { "" };
                if has_bounds(lat) {
                    format!("cell areas from the bounds of {lat} and {lon}{grid}")
                } else {
                    format!(
                        "cell areas from {lat} and {lon}, with bounds halfway between the points{grid}"
                    )
                }
            }
        }
    }
}

/// What a one-dimensional coordinate is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Axis {
    Lat {
        rotated: bool,
    },
    Lon {
        rotated: bool,
    },
    /// Projected x or y.
    Projected,
}

fn text<'a>(array: &'a Array, key: &str) -> Option<&'a str> {
    array.attrs.get(key).and_then(Value::as_str)
}

fn axis_of(array: &Array) -> Option<Axis> {
    let standard = text(array, "standard_name").unwrap_or("");
    let units = text(array, "units").unwrap_or("").trim();
    let axis = text(array, "axis").unwrap_or("");
    match standard {
        "latitude" => return Some(Axis::Lat { rotated: false }),
        "longitude" => return Some(Axis::Lon { rotated: false }),
        "grid_latitude" => return Some(Axis::Lat { rotated: true }),
        "grid_longitude" => return Some(Axis::Lon { rotated: true }),
        "projection_x_coordinate" | "projection_y_coordinate" => return Some(Axis::Projected),
        _ => {}
    }
    match units {
        "degrees_north" | "degree_north" | "degrees_N" | "degree_N" | "degreesN" | "degreeN" => {
            return Some(Axis::Lat { rotated: false });
        }
        "degrees_east" | "degree_east" | "degrees_E" | "degree_E" | "degreesE" | "degreeE" => {
            return Some(Axis::Lon { rotated: false });
        }
        _ => {}
    }
    let degrees = units.starts_with("degree");
    match axis {
        "Y" if degrees => Some(Axis::Lat { rotated: true }),
        "X" if degrees => Some(Axis::Lon { rotated: true }),
        "X" | "Y" => Some(Axis::Projected),
        _ => None,
    }
}

/// The names `cell_measures` gives for `measure` ("area: areacella").
fn measure<'a>(attrs: &'a serde_json::Map<String, Value>, measure: &str) -> Option<&'a str> {
    let value = attrs.get("cell_measures")?.as_str()?;
    let mut tokens = value.split_whitespace();
    while let Some(t) = tokens.next() {
        let name = tokens.next();
        if t.trim_end_matches(':') == measure {
            return name;
        }
    }
    None
}

/// Where the weights for a mean of `var` over area come from, from the
/// metadata alone; `Err` says why there are none.
pub fn detect(dataset: &Dataset, var: &Array) -> Result<Detected, String> {
    let ends_with = |dims: &[String]| !dims.is_empty() && var.dims.ends_with(dims);
    let mut hint = String::new();
    if let Some(name) = measure(&var.attrs, "area") {
        match dataset.arrays.get(name) {
            Some(area) if ends_with(&area.dims) => {
                return Ok(Detected {
                    dims: area.dims.clone(),
                    how: How::Measure(name.to_string()),
                });
            }
            Some(area) => {
                hint = format!(
                    "; its cell areas {name} have dimensions ({}), which are not its last ones",
                    area.dims.join(", ")
                );
            }
            None => {
                hint = format!(
                    "; its cell areas ({name}) are not in the dataset, add the file with them"
                );
            }
        }
    }
    if let Some(mapping) = text(var, "grid_mapping") {
        let healpix = grid_mapping_names(mapping).iter().any(|m| {
            dataset
                .arrays
                .get(*m)
                .and_then(|a| text(a, "grid_mapping_name"))
                .is_some_and(|n| n.eq_ignore_ascii_case("healpix"))
        });
        if healpix && let Some(last) = var.dims.last() {
            return Ok(Detected {
                dims: vec![last.clone()],
                how: How::Equal,
            });
        }
    }
    // Dimension coordinates of the variable that are latitude or longitude.
    let axes: Vec<(usize, Axis)> = var
        .dims
        .iter()
        .enumerate()
        .filter_map(|(i, d)| {
            let c = dataset.arrays.get(d)?;
            (c.dims.len() == 1 && c.dims[0] == *d)
                .then(|| axis_of(c))
                .flatten()
                .map(|a| (i, a))
        })
        .collect();
    let lat = axes
        .iter()
        .find(|(_, a)| matches!(a, Axis::Lat { .. }))
        .copied();
    let lon = axes
        .iter()
        .find(|(_, a)| matches!(a, Axis::Lon { .. }))
        .copied();
    let n = var.dims.len();
    if let (Some((i, Axis::Lat { rotated })), Some((j, _))) = (lat, lon) {
        if i.min(j) + 2 != n || i.max(j) + 1 != n {
            return Err(format!(
                "{} and {} must be its last two dimensions",
                var.dims[i], var.dims[j]
            ));
        }
        return Ok(Detected {
            dims: var.dims[n - 2..].to_vec(),
            how: How::LatLon {
                lat: var.dims[i].clone(),
                lon: var.dims[j].clone(),
                lat_first: i < j,
                rotated,
            },
        });
    }
    if axes.iter().any(|(_, a)| *a == Axis::Projected) {
        return Err(format!(
            "it is on a projected grid (x, y); a mean over area needs its cell areas (cell_measures){hint}"
        ));
    }
    // Latitude and longitude as auxiliary coordinates: 2D or unstructured.
    let auxiliary: Vec<&Array> = text(var, "coordinates")
        .map(|c| {
            c.split_whitespace()
                .filter_map(|n| dataset.arrays.get(n))
                .collect()
        })
        .unwrap_or_default();
    if let Some(a) = auxiliary
        .iter()
        .find(|a| matches!(axis_of(a), Some(Axis::Lat { .. })))
    {
        let kind = if a.dims.len() >= 2 {
            "a curvilinear grid (two-dimensional latitude and longitude)"
        } else if a.dims.first().is_some_and(|d| d == "values") {
            "a reduced Gaussian grid"
        } else {
            "an unstructured grid"
        };
        return Err(format!(
            "it is on {kind}; a mean over area needs its cell areas (cell_measures){hint}"
        ));
    }
    Err(format!(
        "found no latitude and longitude among its dimensions ({}){hint}",
        var.dims.join(", ")
    ))
}

/// The weights over `detected.dims` (the last dimensions of `var`), C order.
pub fn weights(dataset: &Dataset, var: &Array, detected: &Detected) -> Result<Vec<f64>, String> {
    let n = detected.dims.len().min(var.shape.len());
    let cells = var.shape[var.shape.len() - n..].iter().product::<u64>() as usize;
    let w = weights_of(dataset, detected, cells)?;
    if w.len() != cells {
        return Err(format!(
            "its area weights have {} values for {cells} cells",
            w.len()
        ));
    }
    if !w.iter().any(|x| *x > 0.0) {
        return Err("its cell areas are all zero or missing".to_string());
    }
    Ok(w)
}

fn weights_of(dataset: &Dataset, detected: &Detected, cells: usize) -> Result<Vec<f64>, String> {
    let array = |name: &str| {
        dataset
            .arrays
            .get(name)
            .ok_or_else(|| format!("{name} is missing"))
    };
    match &detected.how {
        How::Measure(name) => {
            let a = array(name)?;
            let mut w = values(a)?;
            for x in &mut w {
                if !x.is_finite() || *x < 0.0 {
                    *x = 0.0;
                }
            }
            Ok(w)
        }
        How::Equal => Ok(vec![1.0; cells]),
        How::LatLon {
            lat,
            lon,
            lat_first,
            ..
        } => {
            let lat_b = bounds(dataset, array(lat)?, Some(90.0))?;
            let lon_b = bounds(dataset, array(lon)?, None)?;
            let wlat: Vec<f64> = lat_b
                .iter()
                .map(|[a, b]| (b.to_radians().sin() - a.to_radians().sin()).abs())
                .collect();
            let wlon: Vec<f64> = if lon_b.len() == 1 {
                vec![1.0]
            } else {
                lon_b.iter().map(|[a, b]| (b - a).abs()).collect()
            };
            let mut w = Vec::with_capacity(wlat.len() * wlon.len());
            if *lat_first {
                for y in &wlat {
                    w.extend(wlon.iter().map(|x| x * y));
                }
            } else {
                for x in &wlon {
                    w.extend(wlat.iter().map(|y| x * y));
                }
            }
            Ok(w)
        }
    }
}

/// The values of a numeric array, masked values as NaN.
fn values(array: &Array) -> Result<Vec<f64>, String> {
    let raw = read_array(array).map_err(|e| format!("cannot read {}: {e}", array.name))?;
    if !matches!(array.dtype.kind, Kind::Float | Kind::Int | Kind::UInt) {
        return Err(format!("{} is not numeric", array.name));
    }
    let mut v = to_f64s(&raw, &array.dtype.to_little()).map_err(|e| e.to_string())?;
    let fill = match array.fill_value {
        FillValue::Float(f) => Some(f),
        FillValue::Int(i) => Some(i as f64),
        FillValue::UInt(u) => Some(u as f64),
        _ => None,
    };
    if let Some(fill) = fill {
        for x in &mut v {
            if *x == fill {
                *x = f64::NAN;
            }
        }
    }
    Ok(v)
}

/// The cell bounds of a 1D coordinate: from its `bounds` variable, or
/// halfway between the points, the ends as far out as their neighbours,
/// within `±limit`.
fn bounds(dataset: &Dataset, coord: &Array, limit: Option<f64>) -> Result<Vec<[f64; 2]>, String> {
    let points = values(coord)?;
    let n = points.len();
    if let Some(b) = text(coord, "bounds").and_then(|name| dataset.arrays.get(name))
        && b.shape == [n as u64, 2]
    {
        let v = values(b)?;
        if v.iter().all(|x| x.is_finite()) {
            return Ok(v.chunks_exact(2).map(|p| [p[0], p[1]]).collect());
        }
    }
    if points.iter().any(|x| !x.is_finite()) {
        return Err(format!("{} has missing values", coord.name));
    }
    let clamp = |x: f64| limit.map_or(x, |l| x.clamp(-l, l));
    if n == 1 {
        return Ok(vec![[points[0], points[0]]]);
    }
    let mut edges = Vec::with_capacity(n + 1);
    edges.push(clamp(points[0] - (points[1] - points[0]) / 2.0));
    for w in points.windows(2) {
        edges.push(clamp((w[0] + w[1]) / 2.0));
    }
    edges.push(clamp(points[n - 1] + (points[n - 1] - points[n - 2]) / 2.0));
    Ok(edges.windows(2).map(|e| [e[0], e[1]]).collect())
}
