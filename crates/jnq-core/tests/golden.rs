//! Equivalence tests: the Rust port must behave exactly like the original JavaScript.
//!
//! `tools/gen-golden.js` runs the ORIGINAL `region-shake.js` / `kmoni-worker.js` (copied unchanged from the Electron
//! build) and records their outputs in `tests/golden/*.json.gz`. These tests replay the same inputs through the port and
//! compare every field. Discrete values (ids, classes, tiers, flags, counts) must be identical; floating point values may
//! differ in the last bits (JS `Math.pow`/`Math.log` and Rust's libm are not bit-identical), so they get a tight tolerance.

use flate2::read::GzDecoder;
use jnq_core::kmoni::{color_to_position, parse_frame_time, pga_color, Layer, ShindoSample};
use jnq_core::shake::{Config, Snapshot, ShakeEngine, StationReg};
use serde_json::Value;
use std::io::Read;

fn load(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name);
    let mut text = String::new();
    GzDecoder::new(std::fs::File::open(&path).unwrap_or_else(|e| panic!("{path:?}: {e} (run `node tools/gen-golden.js`)")))
        .read_to_string(&mut text)
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

const EPS: f64 = 1e-9;

/// JSON `null` is how JS serialised +/-Infinity and NaN.
fn close(got: f64, want: &Value, what: &str) {
    match want.as_f64() {
        None => assert!(!got.is_finite(), "{what}: expected non-finite (null), got {got}"),
        Some(w) => assert!((got - w).abs() <= EPS * (1.0 + w.abs()), "{what}: got {got}, JS gave {w}"),
    }
}

// ---------------------------------------------------------------------------------------------------------------

#[test]
fn kmoni_colour_math_matches_the_worker() {
    let g = load("kmoni-math.json.gz");

    let mut worst = 0.0f64;
    let mut n = 0;
    for c in g["colors"].as_array().unwrap() {
        let rgb: Vec<u8> = c[0].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as u8).collect();
        let got = color_to_position(rgb[0], rgb[1], rgb[2]);
        match (got, c[1].as_f64()) {
            (None, None) => {}
            (Some(a), Some(b)) => {
                worst = worst.max((a - b).abs());
                assert!((a - b).abs() < 1e-12, "rgb {rgb:?}: got {a}, JS gave {b}");
            }
            (a, b) => panic!("rgb {rgb:?}: online/offline disagrees: got {a:?}, JS gave {b:?}"),
        }
        n += 1;
    }
    println!("{n} colours compared, worst difference {worst:e}");

    for p in g["pga"].as_array().unwrap() {
        let gal = p[0].as_f64().unwrap_or(f64::NAN);
        assert_eq!(pga_color(gal), p[1].as_str().unwrap(), "pgaColor({gal})");
    }
    for t in g["times"].as_array().unwrap() {
        assert_eq!(parse_frame_time(t[0].as_str().unwrap()), t[1].as_i64(), "parseFrameTime({})", t[0]);
    }
    for (name, layer) in [("jma_s", Layer::JmaS), ("acmap_s", Layer::AcmapS), ("vcmap_s", Layer::VcmapS)] {
        for pv in g["scales"][name].as_array().unwrap() {
            close(layer.to_value(pv[0].as_f64().unwrap()), &pv[1], &format!("{name}.toValue({})", pv[0]));
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------

fn s(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn compare_regions(got: &[jnq_core::shake::RegionOut], want: &Value, at: &str) {
    let want = want.as_array().unwrap();
    let ids = |v: Vec<&str>| v.join(",");
    assert_eq!(
        got.len(),
        want.len(),
        "{at}: region count differs\n  got : {}\n  want: {}",
        ids(got.iter().map(|r| r.id.as_str()).collect()),
        ids(want.iter().map(|r| s(&r["id"])).collect())
    );
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        let at = format!("{at} region[{i}] {}", g.id);
        assert_eq!(g.id, s(&w["id"]), "{at}: id");
        assert_eq!(g.tier as i64, w["tier"].as_i64().unwrap(), "{at}: tier");
        assert_eq!(g.cur_tier as i64, w["curTier"].as_i64().unwrap(), "{at}: curTier");
        assert_eq!(g.held, w["held"].as_bool().unwrap(), "{at}: held");
        assert_eq!(g.cls, s(&w["cls"]), "{at}: cls");
        assert_eq!(g.n_stations as i64, w["nStations"].as_i64().unwrap(), "{at}: nStations");
        assert_eq!(g.n_votes as i64, w["nVotes"].as_i64().unwrap(), "{at}: nVotes");
        assert_eq!(g.level as i64, w["level"].as_i64().unwrap(), "{at}: level");
        close(g.peak, &w["peak"], &format!("{at}: peak"));
        for a in 0..2 {
            for b in 0..2 {
                close(g.bounds[a][b], &w["bounds"][a][b], &format!("{at}: bounds[{a}][{b}]"));
            }
        }
    }
}

fn compare(snap: &Snapshot, want: &Value, at: &str) {
    assert_eq!(snap.changed, want["fired"].as_bool().unwrap(), "{at}: onChange fired");
    compare_regions(&snap.regions, &want["regions"], &format!("{at} regions"));
    compare_regions(&snap.all, &want["all"], &format!("{at} all"));

    let wc = want["cells"].as_array().unwrap();
    assert_eq!(snap.cells.len(), wc.len(), "{at}: cell count");
    for (i, (g, w)) in snap.cells.iter().zip(wc).enumerate() {
        let at = format!("{at} cell[{i}] {}", g.id);
        assert_eq!(g.id, s(&w["id"]), "{at}: id");
        assert_eq!(g.tier as i64, w["tier"].as_i64().unwrap(), "{at}: tier");
        assert_eq!(g.held, w["held"].as_bool().unwrap(), "{at}: held");
        assert_eq!(g.cls, s(&w["cls"]), "{at}: cls");
        assert_eq!(g.n_votes as i64, w["nVotes"].as_i64().unwrap(), "{at}: nVotes");
        close(g.peak, &w["peak"], &format!("{at}: peak"));
        for a in 0..2 {
            close(g.center[a], &w["center"][a], &format!("{at}: center[{a}]"));
            for b in 0..2 {
                close(g.bounds[a][b], &w["bounds"][a][b], &format!("{at}: bounds[{a}][{b}]"));
            }
        }
    }

    match (&snap.live_max, want["liveMax"].is_null()) {
        (None, true) => {}
        (Some(g), false) => {
            let w = &want["liveMax"];
            assert_eq!(g.code, s(&w["code"]), "{at}: liveMax.code");
            assert_eq!(g.cls, s(&w["cls"]), "{at}: liveMax.cls");
            assert_eq!(g.tier as i64, w["tier"].as_i64().unwrap(), "{at}: liveMax.tier");
            assert_eq!(g.region.as_deref(), w["region"].as_str(), "{at}: liveMax.region");
            close(g.peak, &w["peak"], &format!("{at}: liveMax.peak"));
        }
        (g, _) => panic!("{at}: liveMax presence differs (got {g:?}, JS {})", want["liveMax"]),
    }

    let (g, w) = (&snap.status, &want["status"]);
    assert_eq!(g.health, s(&w["health"]), "{at}: status.health");
    assert_eq!(g.stations as i64, w["stations"].as_i64().unwrap(), "{at}: status.stations");
    assert_eq!(g.regions as i64, w["regions"].as_i64().unwrap(), "{at}: status.regions");
    assert_eq!(g.events as i64, w["events"].as_i64().unwrap(), "{at}: status.events");
    assert_eq!(g.enabled, w["enabled"].as_bool().unwrap(), "{at}: status.enabled");
    assert_eq!(g.test, w["test"].as_bool().unwrap(), "{at}: status.test");
    assert_eq!(g.last_tick, w["lastTick"].as_i64().unwrap(), "{at}: status.lastTick");
}

#[test]
fn config_matches_the_javascript_cfg() {
    let g = load("shake-scenario.json.gz");
    let (js, c) = (&g["cfg"], Config::default());
    let num = |k: &str| js[k].as_f64().unwrap_or_else(|| panic!("CFG.{k} missing"));
    assert_eq!(c.max_search_km, num("MAX_SEARCH_KM"));
    assert_eq!(c.peak_weight_km, num("PEAK_WEIGHT_KM"));
    assert_eq!(c.isolated_weight, num("ISOLATED_WEIGHT"));
    assert_eq!(c.isolated_diff, num("ISOLATED_DIFF"));
    assert_eq!(c.score_ratio, num("SCORE_RATIO"));
    assert_eq!(c.score_offset, num("SCORE_OFFSET"));
    assert_eq!(c.min_diff, num("MIN_DIFF"));
    assert_eq!(c.no_change_penalty, num("NO_CHANGE_PENALTY"));
    assert_eq!(c.max_near as f64, num("MAX_NEAR"));
    assert_eq!(c.confirm_weaker_points as f64, num("CONFIRM_WEAKER_POINTS"));
    assert_eq!(c.confirm_weak_points as f64, num("CONFIRM_WEAK_POINTS"));
    assert_eq!(c.history as f64, num("HISTORY"));
    assert_eq!(c.history_max_age_ms as f64, num("HISTORY_MAX_AGE_MS"));
    assert_eq!(c.warmup_frames as f64, num("WARMUP_FRAMES"));
    assert_eq!(c.gap_reset_ms as f64, num("GAP_RESET_MS"));
    assert_eq!(c.min_tick_ms as f64, num("MIN_TICK_MS"));
    assert_eq!(c.feed_dead_ms as f64, num("FEED_DEAD_MS"));
    assert_eq!(c.live_window_ms as f64, num("LIVE_WINDOW_MS"));
    assert_eq!(c.mass_rise_fraction, num("MASS_RISE_FRACTION"));
    assert_eq!(c.stale_unchanged_fraction, num("STALE_UNCHANGED_FRACTION"));
    assert_eq!(c.stale_ticks as f64, num("STALE_TICKS"));
    assert_eq!(c.no_shindo_ticks as f64, num("NO_SHINDO_TICKS"));
    assert_eq!(c.offline_fraction, num("OFFLINE_FRACTION"));
    assert_eq!(c.grid_deg, num("GRID_DEG"));
    assert_eq!(c.pad_deg, num("PAD_DEG"));
    assert_eq!(c.min_span_deg, num("MIN_SPAN_DEG"));
    assert_eq!(js["PEAK_LEVEL_ONLY"].as_bool().unwrap(), c.peak_level_only);
    for i in 0..5 {
        assert_eq!(c.merge_km[i], js["MERGE_KM"][i].as_f64().unwrap());
        assert_eq!(c.expire_s[i] as f64, js["EXPIRE_S"][i].as_f64().unwrap());
    }
}

/// Replays 297 operations (quakes, merges, a stuck sensor, an island, offline stations, a dead feed, every health
/// state, enable/disable, test mode) and compares every output with what the original JavaScript produced.
#[test]
fn shake_engine_matches_the_javascript_engine() {
    let g = load("shake-scenario.json.gz");
    let ops = g["ops"].as_array().unwrap();
    let regs: Vec<StationReg> = serde_json::from_value(ops[0]["stations"].clone()).unwrap();
    let mut eng = ShakeEngine::new(Config::default());
    let mut cur: Vec<Option<f64>> = vec![None; regs.len()];
    let mut with_regions = 0;

    for (k, op) in ops.iter().enumerate() {
        let kind = s(&op["op"]);
        let wall = op["wall"].as_i64().unwrap();
        let at = format!("op #{k} ({kind} @ wall {wall})");
        let snap = match kind {
            "register" => {
                for r in &regs {
                    eng.register_station(r, wall);
                }
                eng.snapshot(wall)
            }
            "ingest" | "ingestTest" => {
                for d in op["set"].as_array().unwrap() {
                    cur[d[0].as_u64().unwrap() as usize] = d[1].as_f64();
                }
                let ups: Vec<ShindoSample> = regs
                    .iter()
                    .zip(&cur)
                    .map(|(r, v)| ShindoSample { code: r.code.clone(), shindo: *v, is_offline: v.is_none() })
                    .collect();
                let now = op["now"].as_i64().unwrap();
                if kind == "ingest" { eng.ingest(&ups, now, wall) } else { eng.ingest_test(&ups, now, wall) }
            }
            "sweep" => eng.sweep(wall),
            "setEnabled" => eng.set_enabled(op["arg"].as_bool().unwrap(), wall),
            "beginTest" => eng.begin_test(wall),
            "endTest" => eng.end_test(wall),
            other => panic!("unknown op {other}"),
        };
        compare(&snap, &op["expect"], &at);
        if !snap.regions.is_empty() {
            with_regions += 1;
        }
    }
    assert!(with_regions > 100, "the scenario should list regions in many frames (got {with_regions})");
    println!("{} operations replayed identically", ops.len());
}
