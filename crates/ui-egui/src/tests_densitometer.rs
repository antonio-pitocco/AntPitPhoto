//! Headless tests of the densitometer tool and the Zone Map view.

use std::time::Duration;

use serde_json::json;

use crate::headless::Headless;
use crate::{LightcraftApp, Services};

const T: Duration = Duration::from_secs(20);
const SETTLE: Duration = Duration::from_secs(120);

fn detail() -> Headless {
    let app = LightcraftApp::new(lightcraft_engine::Session::with_demo(), Services { png: None, ..Default::default() });
    let mut h = Headless::new(app, [1200.0, 800.0], 1.0);
    let r = h.request("ui.set", json!({"view": "detail"}), T);
    assert_eq!(r["ok"], true, "{r}");
    h.settle(SETTLE);
    h
}

fn image_rect(h: &Headless) -> egui::Rect {
    h.app.widgets.iter().find(|(w, _)| w == "canvas:image").map(|(_, r)| *r).expect("the photo is on screen")
}

/// A click on the photo with the densitometer reads that point; a drag reads a rectangle with its
/// percentiles; the readout is on screen; switching the tool off forgets the reading.
#[test]
fn densitometer_reads_a_point_and_a_rectangle_of_the_photo() {
    let mut h = detail();
    let r = h.request("engine.execute", json!({"command": "tool.densitometer"}), T);
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(h.app.ui.tool, "densitometer");
    h.settle(SETTLE);
    let img = image_rect(&h);
    let c = img.center();
    let r = h.request("ui.drag", json!({"x": c.x, "y": c.y, "toX": c.x, "toY": c.y, "steps": 2}), T);
    assert_eq!(r["ok"], true, "{r}");
    h.settle(SETTLE);
    let reading = h.app.ui.density.clone().expect("a reading");
    assert!(reading.to.is_none(), "a click is a point");
    assert!((reading.at.x - 0.5).abs() < 0.05 && (reading.at.y - 0.5).abs() < 0.05, "{:?}", reading.at);
    let zone = reading.result["zone"].as_u64().expect("a zone");
    assert!(zone <= 10);
    assert!(reading.result["lab"][0].as_f64().is_some());
    assert!(h.app.widgets.iter().any(|(w, _)| w == "densityReadout"), "the readout is shown");
    // the same point through the command reads the same numbers
    let direct = h.request("engine.execute", json!({"command": "develop.sample", "params": {"point": [reading.at.x, reading.at.y]}}), T);
    assert_eq!(direct["result"]["regions"][0]["lab"], reading.result["lab"], "{direct}");
    assert_eq!(direct["result"]["cached"], true, "the render is reused while nothing changes");
    // a drag: a rectangle with percentiles
    let (a, b) = (img.lerp_inside(egui::vec2(0.2, 0.2)), img.lerp_inside(egui::vec2(0.6, 0.7)));
    let r = h.request("ui.drag", json!({"x": a.x, "y": a.y, "toX": b.x, "toY": b.y, "steps": 6}), T);
    assert_eq!(r["ok"], true, "{r}");
    h.settle(SETTLE);
    let reading = h.app.ui.density.clone().expect("a reading");
    assert!(reading.to.is_some(), "a drag is a rectangle");
    assert!(reading.result["percentiles"]["gray"]["p50"].as_f64().is_some(), "{}", reading.result);
    assert!(reading.result["pixels"].as_u64().unwrap_or(0) > 1000);
    let lines = crate::panels::detail::density_lines(&reading.result);
    assert_eq!(lines.len(), 4, "{lines:?}");
    // off: no tool, no reading
    let r = h.request("engine.execute", json!({"command": "tool.densitometer"}), T);
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(h.app.ui.tool, "");
    assert!(h.app.ui.density.is_none());
}

/// View ▸ Zone Map turns the loupe's overlay into the zones and back.
#[test]
fn zone_map_is_the_loupe_overlay_while_on() {
    let mut h = detail();
    let id = h.app.session.active().expect("active photo");
    let d = (*h.app.session.develop_of(id).unwrap_or_default()).clone();
    assert_eq!(crate::panels::detail::view_overlay(&h.app, &d), lightcraft_pipeline::Overlay::None);
    let r = h.request("engine.execute", json!({"command": "view.zoneMap"}), T);
    assert_eq!(r["result"]["on"], true, "{r}");
    assert_eq!(crate::panels::detail::view_overlay(&h.app, &d), lightcraft_pipeline::Overlay::Zones);
    h.settle(SETTLE);
    let r = h.request("engine.execute", json!({"command": "view.zoneMap", "params": {"on": false}}), T);
    assert_eq!(r["result"]["on"], false, "{r}");
    assert_eq!(crate::panels::detail::view_overlay(&h.app, &d), lightcraft_pipeline::Overlay::None);
}
