//! `develop.sample`: a densitometer. What the active photo prints as, read off the render an export
//! makes (sRGB, 16 bit, no output sharpening): the output value, CIE L*a*b*, the Zone System zone and,
//! over an area, the percentiles and how much of it sits in each zone — the numbers a printer reads
//! off a test strip to place a white or a black, without exporting and measuring the file outside.
//!
//! Zones follow L*: zone = L*/10 rounded, so Zone V is L* 50 (18 % grey), Zone 0 the paper's black
//! and Zone X its white. The grey value is what an image editor shows for the exported 8-bit file
//! (Rec. 601 weights on the encoded values, as PIL's `L` mode).

use std::sync::{Arc, Mutex, PoisonError};

use lightcraft_geom::{Affine, Point};
use serde_json::{Value, json};

use super::{CommandSpec, bad, cmd, has_active, str_param};
use crate::{Result, Session};

const C: &str = "develop.sample";

/// Long edge of the measured render unless `size` says otherwise (the size print tests are read at).
pub const DEFAULT_SIZE: u64 = 1800;
/// Largest point window radius (pixels of the measured render).
const MAX_RADIUS: u64 = 50;
/// Percentiles reported for an area.
const PERCENTILES: [(&str, f64); 5] = [("p0.5", 0.5), ("p5", 5.0), ("p50", 50.0), ("p95", 95.0), ("p99.5", 99.5)];
/// Grey values (0–255) counted as full black / paper white.
const FULL_BLACK: f64 = 2.0;
const FULL_WHITE: f64 = 253.0;

/// The measured render: encoded sRGB values 0..1, and the map from its pixels to normalized photo
/// coordinates.
pub struct Measured {
    pub width: usize,
    pub height: usize,
    pub px: Vec<[f32; 3]>,
    pub to_norm: Affine,
}

/// The last render measured: one photo, its settings and size (the key) — consecutive samples of an
/// unchanged photo read the same pixels instead of rendering again.
type Cached = Option<((u64, u64, u64, usize, usize, Option<lightcraft_preview::Hash128>), Arc<Measured>)>;
static LAST: Mutex<Cached> = Mutex::new(None);

pub fn specs() -> Vec<CommandSpec> {
    vec![cmd!(
        query "develop.sample",
        "Densitometer",
        [],
        None,
        "{point?: [x, y], rect?: [x0, y0, x1, y1], regions?: [{point | rect, name?}], radius?: px around a point (default 2, 0..50), coords?: photo (default: normalized like masks, the uncropped photo) | export (normalized to the rendered, cropped picture), size?: long edge of the measured render (default 1800; 0 = full size)} → {width, height, cached, regions: [{name?, point | rect, pixels, rgb: mean 0–255, gray: 0–255, lab: [L*, a*, b*], zone: 0–10, zoneName: 0…X, and for an area: percentiles {gray, L} at 0.5/5/50/95/99.5, zones: share of the area per zone, fullBlack (gray ≤ 2), fullWhite (gray ≥ 253)}]} — what the photo prints as, read off the render an export makes (sRGB 16 bit, no output sharpening); no region measures the whole picture. Zone = L*/10 rounded (Zone V = L* 50 = 18 % grey)",
        has_active,
        sample
    )]
}

/// The render of photo `id` that `develop.sample` measures (cached while the photo, its settings and
/// the size are unchanged).
pub fn measured(s: &mut Session, id: lightcraft_catalog::PhotoId, size: u64) -> Result<(Arc<Measured>, bool)> {
    let p = s.catalog.photo(id).ok_or_else(|| bad(C, "no such photo"))?.clone();
    let opts = crate::export::ExportOptions::from_params(&json!({"format": "tiff", "longEdge": size, "bitDepth": 16, "colorSpace": "srgb"}))
        .map_err(|e| bad(C, e.to_string()))?;
    let (w, h) = crate::export::output_size(&p, &opts);
    let job = s.export_job(id, w, h, lightcraft_pipeline::OutputSpace::Srgb, lightcraft_pipeline::OutputDepth::U16).map_err(|e| bad(C, e))?;
    let key = (job.key, id.0, s.library_generation(), w, h, job.source_key);
    if let Some((k, m)) = LAST.lock().unwrap_or_else(PoisonError::into_inner).as_ref()
        && *k == key
    {
        return Ok((m.clone(), true));
    }
    let settings = job.settings.clone();
    let r = job.run().rendered.map_err(|e| crate::EngineError::Other(format!("{C}: {e}")))?;
    let (rw, rh) = (r.image.width, r.image.height);
    let px: Vec<[f32; 3]> = match r.deep.as_ref().map(|d| &d.samples) {
        Some(lightcraft_pipeline::DeepSamples::U16(v)) if v.len() == rw * rh * 3 => {
            v.as_chunks::<3>().0.iter().map(|c| c.map(|x| x as f32 / 65535.0)).collect()
        }
        _ => r.image.data.iter().map(|c| [c[0], c[1], c[2]].map(|x| x as f32 / 255.0)).collect(),
    };
    let frame =
        lightcraft_pipeline::geometry::Frame::with_lens(p.width.max(1) as usize, p.height.max(1) as usize, &settings, true, p.embedded_lens.as_ref());
    let m = Arc::new(Measured { width: rw, height: rh, px, to_norm: frame.out_to_norm(rw, rh) });
    *LAST.lock().unwrap_or_else(PoisonError::into_inner) = Some((key, m.clone()));
    Ok((m, false))
}

/// Linear-light CIE L*a*b* (D65) of an encoded sRGB colour.
pub fn lab_of(c: [f32; 3]) -> [f64; 3] {
    let [r, g, b] = c.map(|v| lightcraft_color::transfer::srgb_to_linear(v.clamp(0.0, 1.0)) as f64);
    let x = (0.4124 * r + 0.3576 * g + 0.1805 * b) / 0.95047;
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let z = (0.0193 * r + 0.1192 * g + 0.9505 * b) / 1.08883;
    let f = |t: f64| if t > 216.0 / 24389.0 { t.cbrt() } else { (24389.0 / 27.0 * t + 16.0) / 116.0 };
    let (fx, fy, fz) = (f(x), f(y), f(z));
    [(116.0 * fy - 16.0).max(0.0), 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

/// The 0–255 grey an image editor shows for an encoded colour (Rec. 601 weights, as PIL's `L`).
pub fn gray_of(c: [f32; 3]) -> f64 {
    255.0 * (0.299 * c[0] as f64 + 0.587 * c[1] as f64 + 0.114 * c[2] as f64)
}

/// Zone (0–10) of a lightness L*.
pub fn zone_of(l: f64) -> u8 {
    (l / 10.0).round().clamp(0.0, 10.0) as u8
}

pub const ZONE_NAMES: [&str; 11] = ["0", "I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X"];

/// Percentile `q` (0..100) of sorted `v`, interpolated between the nearest ranks (as numpy).
fn percentile(v: &[f64], q: f64) -> f64 {
    match v.len() {
        0 => 0.0,
        1 => v[0],
        n => {
            let pos = q.clamp(0.0, 100.0) / 100.0 * (n - 1) as f64;
            let (i, t) = (pos.floor() as usize, pos.fract());
            let a = v.get(i).copied().unwrap_or(0.0);
            let b = v.get(i + 1).copied().unwrap_or(a);
            a + (b - a) * t
        }
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// The numbers of a set of pixels of `m`; `area`: also percentiles and the zone shares.
pub fn measure(m: &Measured, idx: &[usize], area: bool) -> Value {
    let n = idx.len().max(1) as f64;
    let mut sum = [0.0f64; 3];
    for &i in idx {
        if let Some(c) = m.px.get(i) {
            for k in 0..3 {
                sum[k] += c[k] as f64;
            }
        }
    }
    let mean = sum.map(|v| (v / n) as f32);
    let lab = lab_of(mean);
    let mut out = json!({
        "pixels": idx.len(),
        "rgb": mean.map(|v| round1(v as f64 * 255.0)),
        "gray": round1(gray_of(mean)),
        "lab": lab.map(round2),
        "zone": zone_of(lab[0]),
        "zoneName": ZONE_NAMES[zone_of(lab[0]) as usize],
    });
    if area {
        let mut grays: Vec<f64> = Vec::with_capacity(idx.len());
        let mut ls: Vec<f64> = Vec::with_capacity(idx.len());
        let mut zones = [0usize; 11];
        let (mut black, mut white) = (0usize, 0usize);
        for &i in idx {
            let Some(c) = m.px.get(i) else { continue };
            let (g, l) = (gray_of(*c), lab_of(*c)[0]);
            black += usize::from(g <= FULL_BLACK);
            white += usize::from(g >= FULL_WHITE);
            zones[zone_of(l) as usize] += 1;
            grays.push(g);
            ls.push(l);
        }
        grays.sort_by(f64::total_cmp);
        ls.sort_by(f64::total_cmp);
        let pct =
            |v: &[f64]| PERCENTILES.iter().map(|(k, q)| ((*k).to_string(), json!(round1(percentile(v, *q))))).collect::<serde_json::Map<_, _>>();
        out["percentiles"] = json!({"gray": pct(&grays), "L": pct(&ls)});
        out["zones"] = json!(zones.map(|z| (z as f64 / n * 10_000.0).round() / 10_000.0));
        out["fullBlack"] = json!((black as f64 / n * 10_000.0).round() / 10_000.0);
        out["fullWhite"] = json!((white as f64 / n * 10_000.0).round() / 10_000.0);
    }
    out
}

/// Normalized numbers `[a, b, …]` of exactly `n` finite values under `key` of `v`.
fn numbers(v: &Value, key: &str, n: usize) -> Result<Option<Vec<f64>>> {
    let Some(x) = v.get(key).filter(|x| !x.is_null()) else { return Ok(None) };
    let nums: Option<Vec<f64>> = match x {
        Value::Array(a) => a.iter().map(|e| e.as_f64().filter(|f| f.is_finite())).collect(),
        Value::Object(o) if n == 2 => ["x", "y"].iter().map(|k| o.get(*k).and_then(Value::as_f64).filter(|f| f.is_finite())).collect(),
        Value::Object(o) => ["x", "y", "w", "h"]
            .iter()
            .map(|k| o.get(*k).and_then(Value::as_f64).filter(|f| f.is_finite()))
            .collect::<Option<Vec<f64>>>()
            .map(|r| vec![r[0], r[1], r[0] + r[2], r[1] + r[3]]),
        _ => None,
    };
    match nums {
        Some(v) if v.len() == n => Ok(Some(v)),
        _ => Err(bad(C, format!("`{key}` must be {} normalized numbers, not {x}", if n == 2 { "[x, y]: two" } else { "[x0, y0, x1, y1]: four" }))),
    }
}

/// Where a region is measured.
pub enum Region {
    Point(Point),
    Rect([f64; 4]),
    Whole,
}

/// The pixels of `m` a region covers. `export`: coordinates normalized to the render itself rather
/// than to the photo; `radius`: the window around a point.
pub fn pixels(m: &Measured, r: &Region, export: bool, radius: usize) -> std::result::Result<Vec<usize>, String> {
    let (w, h) = (m.width, m.height);
    let to_px = |q: Point| -> Option<(f64, f64)> {
        if export {
            Some((q.x * w as f64, q.y * h as f64))
        } else {
            let p = m.to_norm.inverse()?.apply(q);
            Some((p.x, p.y))
        }
    };
    match r {
        Region::Whole => Ok((0..w * h).collect()),
        Region::Point(q) => {
            let (x, y) = to_px(*q).ok_or("the photo's frame can't be inverted")?;
            if !(x >= 0.0 && y >= 0.0 && x < w as f64 && y < h as f64) {
                return Err(format!("the point [{:.4}, {:.4}] is outside the picture (cropped away?)", q.x, q.y));
            }
            let (cx, cy) = (x as usize, y as usize);
            let (x0, x1) = (cx.saturating_sub(radius), (cx + radius).min(w - 1));
            let (y0, y1) = (cy.saturating_sub(radius), (cy + radius).min(h - 1));
            Ok((y0..=y1).flat_map(|yy| (x0..=x1).map(move |xx| yy * w + xx)).collect())
        }
        Region::Rect([a, b, c, d]) => {
            let (x0, x1, y0, y1) = (a.min(*c), a.max(*c), b.min(*d), b.max(*d));
            let inside = |q: Point| q.x >= x0 && q.x <= x1 && q.y >= y0 && q.y <= y1;
            let mut out = Vec::new();
            for yy in 0..h {
                for xx in 0..w {
                    let (cx, cy) = (xx as f64 + 0.5, yy as f64 + 0.5);
                    let q = if export { Point::new(cx / w as f64, cy / h as f64) } else { m.to_norm.apply(Point::new(cx, cy)) };
                    if inside(q) {
                        out.push(yy * w + xx);
                    }
                }
            }
            if out.is_empty() {
                return Err(format!("the rectangle [{x0:.4}, {y0:.4}, {x1:.4}, {y1:.4}] covers no pixel of the picture"));
            }
            Ok(out)
        }
    }
}

/// The region a parameter object names (`point` or `rect`), if any.
fn region_of(v: &Value) -> Result<Option<Region>> {
    match (numbers(v, "point", 2)?, numbers(v, "rect", 4)?) {
        (Some(_), Some(_)) => Err(bad(C, "give `point` or `rect`, not both")),
        (Some(p), None) => Ok(Some(Region::Point(Point::new(p[0], p[1])))),
        (None, Some(r)) => {
            if (r[2] - r[0]).abs() < 1e-9 || (r[3] - r[1]).abs() < 1e-9 {
                return Err(bad(C, "`rect` has no area"));
            }
            Ok(Some(Region::Rect([r[0], r[1], r[2], r[3]])))
        }
        (None, None) => Ok(None),
    }
}

fn sample(s: &mut Session, p: &Value) -> Result<Value> {
    let id = s.active().ok_or_else(|| bad(C, "no active photo"))?;
    let size = match p.get("size") {
        None | Some(Value::Null) => DEFAULT_SIZE,
        Some(v) => v.as_u64().filter(|n| *n <= 65_535).ok_or_else(|| bad(C, "`size` must be a whole number of pixels 0..65535"))?,
    };
    let radius = match p.get("radius") {
        None | Some(Value::Null) => 2,
        Some(v) => {
            v.as_u64().filter(|n| *n <= MAX_RADIUS).ok_or_else(|| bad(C, format!("`radius` must be a whole number of pixels 0..{MAX_RADIUS}")))?
        }
    } as usize;
    let export = match str_param(p, "coords") {
        None | Some("photo") => false,
        Some("export") => true,
        Some(o) => return Err(bad(C, format!("`coords` must be photo or export, not {o:?}"))),
    };
    // the regions: `regions`, else `point` / `rect`, else the whole picture
    let mut regions: Vec<(Option<String>, Region, Value)> = Vec::new();
    if let Some(list) = p.get("regions").filter(|v| !v.is_null()) {
        let list = list.as_array().ok_or_else(|| bad(C, "`regions` must be a list of {point | rect, name?}"))?;
        if list.is_empty() || list.len() > 64 {
            return Err(bad(C, "`regions` takes 1 to 64 regions"));
        }
        for r in list {
            let region = region_of(r)?.ok_or_else(|| bad(C, format!("a region needs `point` or `rect`: {r}")))?;
            let at = r.get("point").or(r.get("rect")).cloned().unwrap_or(Value::Null);
            regions.push((str_param(r, "name").map(str::to_string), region, at));
        }
        if region_of(p)?.is_some() {
            return Err(bad(C, "give `regions` or `point` / `rect`, not both"));
        }
    } else if let Some(r) = region_of(p)? {
        let at = p.get("point").or(p.get("rect")).cloned().unwrap_or(Value::Null);
        regions.push((str_param(p, "name").map(str::to_string), r, at));
    } else {
        regions.push((None, Region::Whole, Value::Null));
    }
    let (m, cached) = measured(s, id, size)?;
    let mut out = Vec::new();
    for (name, r, at) in &regions {
        let idx = pixels(&m, r, export, radius).map_err(|e| bad(C, e))?;
        let mut v = measure(&m, &idx, !matches!(r, Region::Point(_)));
        if let Some(n) = name {
            v["name"] = json!(n);
        }
        match r {
            Region::Point(_) => v["point"] = at.clone(),
            Region::Rect(_) => v["rect"] = at.clone(),
            Region::Whole => v["whole"] = json!(true),
        }
        out.push(v);
    }
    Ok(json!({"width": m.width, "height": m.height, "cached": cached, "coords": if export { "export" } else { "photo" }, "regions": out}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lab_and_zones_of_greys() {
        assert_eq!(lab_of([0.0; 3])[0], 0.0);
        assert!((lab_of([1.0; 3])[0] - 100.0).abs() < 0.01);
        // 18 % grey (sRGB 0.4614 ≈ 118/255) is L* 50, Zone V
        let mid = lightcraft_color::transfer::linear_to_srgb(0.184);
        let l = lab_of([mid; 3]);
        assert!((l[0] - 50.0).abs() < 0.2 && l[1].abs() < 0.01 && l[2].abs() < 0.01, "{l:?}");
        assert_eq!(zone_of(l[0]), 5);
        assert_eq!((zone_of(0.0), zone_of(4.9), zone_of(5.1), zone_of(96.0), zone_of(100.0)), (0, 0, 1, 10, 10));
        assert!((gray_of([1.0, 1.0, 1.0]) - 255.0).abs() < 1e-9);
        // a warm tone has a positive b*
        assert!(lab_of([0.5, 0.45, 0.38])[2] > 3.0);
    }

    #[test]
    fn percentiles_interpolate_like_numpy() {
        let v: Vec<f64> = (0..=10).map(f64::from).collect();
        assert_eq!(percentile(&v, 50.0), 5.0);
        assert_eq!(percentile(&v, 95.0), 9.5);
        assert_eq!(percentile(&[3.0], 99.5), 3.0);
        assert_eq!(percentile(&[], 50.0), 0.0);
    }

    fn ramp(w: usize, h: usize) -> Measured {
        // left to right from black to white; the photo's frame is the picture itself
        let px = (0..w * h).map(|i| [(i % w) as f32 / (w - 1) as f32; 3]).collect();
        Measured { width: w, height: h, px, to_norm: Affine([1.0 / w as f64, 0.0, 0.0, 1.0 / h as f64, 0.0, 0.0]) }
    }

    #[test]
    fn points_and_rectangles_read_their_own_pixels() {
        let m = ramp(101, 20);
        let left = measure(&m, &pixels(&m, &Region::Point(Point::new(0.0, 0.5)), false, 0).unwrap(), false);
        assert_eq!(left["gray"], 0.0);
        assert_eq!(left["zone"], 0);
        let right = measure(&m, &pixels(&m, &Region::Point(Point::new(0.999, 0.5)), false, 2).unwrap(), false);
        assert_eq!(right["zoneName"], "X");
        // the right fifth: its percentiles go from about 204 to 255 (L* 82 to 100), zones VIII to X
        let r = measure(&m, &pixels(&m, &Region::Rect([0.8, 0.0, 1.0, 1.0]), false, 0).unwrap(), true);
        let p = &r["percentiles"]["gray"];
        assert!(p["p0.5"].as_f64().unwrap() > 200.0 && p["p99.5"].as_f64().unwrap() > 254.0, "{p}");
        let z = r["zones"].as_array().unwrap();
        let share = |k: usize| z[k].as_f64().unwrap();
        assert!(share(8) + share(9) + share(10) > 0.99 && share(9) + share(10) > 0.75, "{z:?}");
        assert!(r["fullWhite"].as_f64().unwrap() > 0.0 && r["fullBlack"].as_f64().unwrap() == 0.0);
        // outside the picture, or an empty rectangle: refused
        assert!(pixels(&m, &Region::Point(Point::new(1.2, 0.5)), false, 0).is_err());
        assert!(pixels(&m, &Region::Rect([1.1, 0.0, 1.3, 1.0]), false, 0).is_err());
        // export coordinates read the same place here
        let a = pixels(&m, &Region::Rect([0.2, 0.2, 0.4, 0.6]), true, 0).unwrap();
        let b = pixels(&m, &Region::Rect([0.2, 0.2, 0.4, 0.6]), false, 0).unwrap();
        assert_eq!(a, b);
    }
}
