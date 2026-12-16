//! Region shake detection.
//!
//! Port of `region-shake.js`, which is itself a port of the shake-detection engine of KyoshinEewViewer for ingen
//! (ingen084, MIT licence): `ShakeDetectionEngine.cs`, `ShakeDetectionParameters.cs`, `KyoshinEvent.cs`,
//! `RealtimeObservationPoint.cs`.
//!
//! How it decides (and why it is NOT "is this station above X?"):
//!  * Every station keeps the last ~10 s of its real-time shindo. Its "rise" is newest - oldest of that window, so a
//!    noisy urban site that always sits at -0.3 never counts; only a station that is actually going UP does.
//!  * A station is "detected" when its neighbours within 60 km agree: each neighbour that is rising adds
//!    `weight * (rise + 0.8)` to a score, each neighbour that is NOT rising subtracts `weight * 0.25`, and the score
//!    must reach 1/3 of the total weight. At least 2 rising neighbours are required.
//!  * A station with (almost) no neighbours - an island - needs a rise of 1.4 on its own.
//!  * Detected stations form events that are merged by distance, expire 20-80 s after the last detection and are only
//!    SHOWN once confirmed (enough stations, or shaking above shindo ~0.5).
//!  * A stuck sensor (steady shindo >= 3 while every neighbour is >= 3 lower) is excluded.
//!
//! This module is pure logic. Every time-dependent call takes the wall clock as a parameter, so behaviour is
//! deterministic and can be replayed against the original JavaScript (see `tests/golden.rs`).
//!
//! Iteration order matters: the JS used `Map`/`Set` (insertion ordered) and its tie-breaking depends on it, so this
//! port uses `IndexMap`/`IndexSet` and `Vec`s wherever order is observable.

use crate::kmoni::ShindoSample;
use crate::util::js_round;
use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

// ---------------------------------------------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Config {
    // ---- ShakeDetectionParameters.cs defaults ----
    pub max_search_km: f64,
    pub peak_weight_km: f64,
    pub isolated_weight: f64,
    pub isolated_diff: f64,
    pub score_ratio: f64,
    pub score_offset: f64,
    pub min_diff: f64,
    pub no_change_penalty: f64,
    pub max_near: usize,
    pub merge_km: [f64; 5],
    pub expire_s: [i64; 5],
    pub confirm_weaker_points: usize,
    pub confirm_weak_points: usize,
    pub history: usize,
    // ---- JN-Quake additions (not in KyoshinEewViewer) ----
    pub history_max_age_ms: i64,
    pub warmup_frames: u32,
    pub gap_reset_ms: i64,
    pub min_tick_ms: i64,
    pub feed_dead_ms: i64,
    pub live_window_ms: i64,
    pub mass_rise_fraction: f64,
    pub stale_unchanged_fraction: f64,
    pub stale_ticks: u32,
    pub no_shindo_ticks: u32,
    pub offline_fraction: f64,
    pub grid_deg: f64,
    pub peak_level_only: bool,
    pub pad_deg: f64,
    pub min_span_deg: f64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_search_km: 60.0,
            peak_weight_km: 14.0,
            isolated_weight: 1.0,
            isolated_diff: 1.4,
            score_ratio: 0.333333,
            score_offset: -0.8,
            min_diff: 0.2,
            no_change_penalty: 0.25,
            max_near: 50,
            merge_km: [90.0, 130.0, 180.0, 250.0, 250.0],
            expire_s: [20, 30, 40, 70, 80],
            confirm_weaker_points: 4,
            confirm_weak_points: 3,
            history: 10,
            history_max_age_ms: 12000,
            warmup_frames: 10,
            gap_reset_ms: 15000,
            min_tick_ms: 500,
            feed_dead_ms: 15000,
            live_window_ms: 10000,
            mass_rise_fraction: 0.7,
            stale_unchanged_fraction: 1.0,
            stale_ticks: 15,
            no_shindo_ticks: 5,
            offline_fraction: 0.6,
            grid_deg: 1.0,
            peak_level_only: true,
            pad_deg: 0.10,
            min_span_deg: 0.30,
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Scale helpers
// ---------------------------------------------------------------------------------------------------------------

/// Station -> JMA region label. The kmoni point list gives `{ region: prefecture, sub_region }`; JMA's own names put
/// the prefecture in front, except for Hokkaido and a few islands.
pub fn canonical_region(prefecture: Option<&str>, sub: Option<&str>) -> Option<String> {
    let p = prefecture.unwrap_or("").trim();
    let s = sub.unwrap_or("").trim();
    if p.is_empty() || p == "-" {
        return None; // the 6 "平塚ST" research sensors have no region
    }
    if s.is_empty() {
        return Some(p.to_string()); // 奈良県 has no sub-areas
    }
    match s {
        "利尻島" | "礼文島" => return Some("北海道利尻礼文".into()),
        "奥尻島" => return Some("北海道奥尻島".into()),
        _ => {}
    }
    if p == "北海道" || matches!(s, "三宅島" | "伊豆大島" | "八丈島" | "新島") {
        return Some(s.to_string());
    }
    Some(format!("{p}{s}"))
}

/// The displayed value is rounded to 0.1 BEFORE it is classified, like t0729's decoder does.
fn r1(v: f64) -> f64 {
    js_round(v * 10.0 + 1e-9) / 10.0
}

/// Display tier from a peak real-time shindo (1 light, 2 shaking, 3 strong, 4 severe).
pub fn tier_of(v: f64) -> i32 {
    if !v.is_finite() {
        return 1;
    }
    let v = r1(v);
    if v >= 5.5 {
        4
    } else if v >= 3.5 {
        3
    } else if v >= 1.5 {
        2
    } else {
        1
    }
}

/// Real-time shindo -> JMA class label (`'0'..'7'`, `'5-'`, `'5+'`, ...).
pub fn jma_class(v: f64) -> &'static str {
    if !v.is_finite() {
        return "?";
    }
    let v = r1(v);
    if v < 0.5 {
        "0"
    } else if v < 1.5 {
        "1"
    } else if v < 2.5 {
        "2"
    } else if v < 3.5 {
        "3"
    } else if v < 4.5 {
        "4"
    } else if v < 5.0 {
        "5-"
    } else if v < 5.5 {
        "5+"
    } else if v < 6.0 {
        "6-"
    } else if v < 6.5 {
        "6+"
    } else {
        "7"
    }
}

/// KyoshinEventLevel: 0 Weaker (< -1), 1 Weak (< 0.5), 2 Medium (< 2.5), 3 Strong (< 4.5), 4 Stronger.
pub fn level_of(v: Option<f64>) -> usize {
    match v {
        Some(v) if v.is_finite() => {
            if v > 4.5 {
                4
            } else if v > 2.5 {
                3
            } else if v > 0.5 {
                2
            } else if v > -1.0 {
                1
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn km_between(a_lat: f64, a_lon: f64, b_lat: f64, b_lon: f64) -> f64 {
    let d2r = std::f64::consts::PI / 180.0;
    let dl = (b_lat - a_lat) * d2r;
    let dn = (b_lon - a_lon) * d2r;
    let h = (dl / 2.0).sin().powi(2) + (a_lat * d2r).cos() * (b_lat * d2r).cos() * (dn / 2.0).sin().powi(2);
    2.0 * 6371.0 * h.sqrt().min(1.0).asin()
}

/// Web-Mercator "y in degrees": equal steps are equal HEIGHTS on the map.
fn merc_y(lat: f64) -> f64 {
    use std::f64::consts::PI;
    (PI / 4.0 + lat * PI / 360.0).tan().ln() * 180.0 / PI
}
fn inv_merc_y(y: f64) -> f64 {
    use std::f64::consts::PI;
    (2.0 * (y * PI / 180.0).exp().atan() - PI / 2.0) * 180.0 / PI
}

// ---------------------------------------------------------------------------------------------------------------
// Public data types (what the UI receives)
// ---------------------------------------------------------------------------------------------------------------

/// A station as registered by the UI (from the kmoni point list).
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StationReg {
    pub code: String,
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub sub_region: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegionOut {
    pub id: String,
    pub tier: i32,
    pub cur_tier: i32,
    pub held: bool,
    pub peak: f64,
    pub cls: String,
    pub n_stations: usize,
    pub n_votes: usize,
    pub level: i32,
    pub bounds: [[f64; 2]; 2],
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CellOut {
    pub id: String,
    pub tier: i32,
    pub held: bool,
    pub peak: f64,
    pub cls: String,
    pub n_votes: usize,
    pub bounds: [[f64; 2]; 2],
    pub center: [f64; 2],
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveMax {
    pub peak: f64,
    pub cls: String,
    pub tier: i32,
    pub code: String,
    pub region: Option<String>,
    pub lat: f64,
    pub lon: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub health: String,
    pub stations: usize,
    pub regions: usize,
    pub events: usize,
    pub enabled: bool,
    pub test: bool,
    pub last_tick: i64,
}

/// Everything the UI can ask the detector for, as of one moment. Pushed to the UI after every change.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// Increases with every call that returns a snapshot; lets the UI drop a stale one that arrives late.
    pub seq: u64,
    /// The detector's visible output changed in this call (the old `onChange` listeners fired).
    pub changed: bool,
    pub regions: Vec<RegionOut>,
    pub all: Vec<RegionOut>,
    pub cells: Vec<CellOut>,
    pub live_max: Option<LiveMax>,
    pub status: Status,
}

// ---------------------------------------------------------------------------------------------------------------
// Internal state
// ---------------------------------------------------------------------------------------------------------------

struct Near {
    idx: usize,
    d: f64,
    w: f64,
}

/// RealtimeObservationPoint
struct Station {
    code: String,
    lat: f64,
    lon: f64,
    region: Option<String>,
    hist: VecDeque<(i64, Option<f64>)>,
    latest: Option<f64>,
    diff: f64,
    avg: f64,
    same: bool,
    valid: bool,
    disabled: bool,
    event: Option<u32>,
    evented_at: i64,
    expire_at: i64,
    near: Vec<Near>,
    has_near: bool,
}

#[derive(Clone)]
struct RegionInfo {
    peak: f64,
    s: f64,
    n: f64,
    w: f64,
    e: f64,
    seen: i64,
}

/// KyoshinEvent
struct Event {
    id: u32,
    created_at: i64,
    level: usize,
    confirmed: bool,
    points: IndexSet<usize>,
    peak_regions: IndexSet<String>,
    info: IndexMap<String, RegionInfo>,
}

pub struct ShakeEngine {
    cfg: Config,
    stations: Vec<Station>,
    by_code: HashMap<String, usize>,
    region_stations: IndexMap<String, Vec<usize>>,
    events: Vec<Event>,
    current: Vec<RegionOut>,
    current_cells: Vec<CellOut>,
    current_all: Vec<RegionOut>,
    live_max: Option<LiveMax>,
    region_peak_all: IndexMap<String, f64>,
    cell_peak: IndexMap<String, f64>,
    region_peak: IndexMap<String, f64>,
    near_dirty: bool,
    enabled: bool,
    test_mode: bool,
    last_tick: i64,
    last_tick_wall: i64,
    registered_at: i64,
    frames: u32,
    health: &'static str,
    no_shindo_ticks: u32,
    stale_ticks: u32,
    last_sig: String,
    evt_seq: u32,
    seq: u64,
}

/// `a.cmp(b)` for the JS comparator `(a, b) => b.x - a.x || ...` pieces: `Some(order)` when the difference is a
/// non-zero number, `None` when it is 0 or NaN (JS treats both as falsy and falls through to the next key).
fn diff_order(d: f64) -> Option<std::cmp::Ordering> {
    if d.is_nan() || d == 0.0 {
        None
    } else if d > 0.0 {
        Some(std::cmp::Ordering::Greater)
    } else {
        Some(std::cmp::Ordering::Less)
    }
}

impl ShakeEngine {
    pub fn new(cfg: Config) -> Self {
        ShakeEngine {
            cfg,
            stations: Vec::new(),
            by_code: HashMap::new(),
            region_stations: IndexMap::new(),
            events: Vec::new(),
            current: Vec::new(),
            current_cells: Vec::new(),
            current_all: Vec::new(),
            live_max: None,
            region_peak_all: IndexMap::new(),
            cell_peak: IndexMap::new(),
            region_peak: IndexMap::new(),
            near_dirty: true,
            enabled: true,
            test_mode: false,
            last_tick: 0,
            last_tick_wall: 0,
            registered_at: 0,
            frames: 0,
            health: "init",
            no_shindo_ticks: 0,
            stale_ticks: 0,
            last_sig: String::new(),
            evt_seq: 0,
            seq: 0,
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }
    pub fn station_count(&self) -> usize {
        self.stations.len()
    }
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }
    pub fn is_test(&self) -> bool {
        self.test_mode
    }
    /// Station codes in registration order (what the feed recorder indexes its frames by).
    pub fn station_codes(&self) -> Vec<String> {
        self.stations.iter().map(|s| s.code.clone()).collect()
    }

    // -----------------------------------------------------------------------------------------------------------
    // Stations
    // -----------------------------------------------------------------------------------------------------------

    /// Returns the station's region id. Registering the same code twice is a no-op.
    pub fn register_station(&mut self, s: &StationReg, wall: i64) -> Option<String> {
        if s.code.is_empty() {
            return None;
        }
        if self.registered_at == 0 {
            self.registered_at = wall;
        }
        let id = canonical_region(s.region.as_deref(), s.sub_region.as_deref());
        if !s.lat.is_finite() || !s.lon.is_finite() {
            return None;
        }
        if self.by_code.contains_key(&s.code) {
            return id;
        }
        let idx = self.stations.len();
        self.stations.push(Station {
            code: s.code.clone(),
            lat: s.lat,
            lon: s.lon,
            region: id.clone(),
            hist: VecDeque::new(),
            latest: None,
            diff: 0.0,
            avg: 0.0,
            same: false,
            valid: false,
            disabled: false,
            event: None,
            evented_at: 0,
            expire_at: 0,
            near: Vec::new(),
            has_near: false,
        });
        self.by_code.insert(s.code.clone(), idx);
        if let Some(rid) = &id {
            self.region_stations.entry(rid.clone()).or_default().push(idx);
        }
        self.near_dirty = true;
        id
    }

    fn distance_weight(&self, km: f64) -> f64 {
        if km <= self.cfg.peak_weight_km {
            return km / self.cfg.peak_weight_km;
        }
        (self.cfg.max_search_km - km) / (self.cfg.max_search_km - self.cfg.peak_weight_km)
    }

    /// SetupNearPoints: the (up to) 50 closest stations within 60 km, with their distance weight.
    fn setup_near(&mut self) {
        let lat_span = self.cfg.max_search_km / 111.0 + 0.01;
        let mut all_near: Vec<Vec<Near>> = Vec::with_capacity(self.stations.len());
        for (pi, p) in self.stations.iter().enumerate() {
            let lon_span = lat_span / (p.lat * std::f64::consts::PI / 180.0).cos().max(0.2);
            let mut cand: Vec<Near> = Vec::new();
            for (qi, q) in self.stations.iter().enumerate() {
                if qi == pi || (q.lat - p.lat).abs() > lat_span || (q.lon - p.lon).abs() > lon_span {
                    continue;
                }
                let d = km_between(p.lat, p.lon, q.lat, q.lon);
                if d < self.cfg.max_search_km {
                    cand.push(Near { idx: qi, d, w: self.distance_weight(d) });
                }
            }
            cand.sort_by(|a, b| a.d.partial_cmp(&b.d).unwrap_or(std::cmp::Ordering::Equal)); // stable, like JS
            cand.truncate(self.cfg.max_near);
            all_near.push(cand);
        }
        for (p, near) in self.stations.iter_mut().zip(all_near) {
            p.has_near = !near.is_empty();
            p.near = near;
        }
        self.near_dirty = false;
    }

    /// RealtimeObservationPoint.LatestIntensity setter: push a sample, then
    /// `rise = newest valid - oldest valid in the window`, `average = sum / HISTORY` (empty slots count as 0).
    fn push_sample(cfg: &Config, p: &mut Station, v: Option<f64>, t: i64) {
        p.same = v.is_some() && p.latest == v;
        p.hist.push_back((t, v));
        while p.hist.len() > cfg.history {
            p.hist.pop_front();
        }
        while p.hist.len() > 1 && t - p.hist[0].0 > cfg.history_max_age_ms {
            p.hist.pop_front();
        }
        p.latest = v;
        let (mut newest, mut oldest, mut total) = (None, None, 0.0);
        for (_, x) in p.hist.iter().rev() {
            let Some(x) = *x else { continue };
            if newest.is_none() {
                newest = Some(x);
            }
            oldest = Some(x);
            total += x;
        }
        p.diff = match (newest, oldest) {
            (Some(n), Some(o)) => n - o,
            _ => 0.0,
        };
        p.avg = total / cfg.history as f64;
        if v.is_some() {
            p.valid = true;
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // KyoshinEvent
    // -----------------------------------------------------------------------------------------------------------

    fn ev(&self, id: u32) -> Option<usize> {
        self.events.iter().position(|e| e.id == id)
    }

    /// evt.info = per-region details for the display (peak shindo, bounding box of its stations, last detection time).
    fn note_region(evt: &mut Event, p: &Station, time: i64) {
        let Some(region) = &p.region else { return };
        let r = evt.info.entry(region.clone()).or_insert(RegionInfo {
            peak: f64::NEG_INFINITY,
            s: p.lat,
            n: p.lat,
            w: p.lon,
            e: p.lon,
            seen: 0,
        });
        if let Some(l) = p.latest {
            if l > r.peak {
                r.peak = l;
            }
        }
        r.s = r.s.min(p.lat);
        r.n = r.n.max(p.lat);
        r.w = r.w.min(p.lon);
        r.e = r.e.max(p.lon);
        r.seen = time;
    }

    /// NOT yet in `events`: the caller pushes it (some callers set `confirmed` first).
    fn new_event(&mut self, time: i64, pi: usize, expire_s: i64) -> Event {
        self.evt_seq += 1;
        let p = &mut self.stations[pi];
        let mut evt = Event {
            id: self.evt_seq,
            created_at: time,
            level: level_of(p.latest),
            confirmed: false,
            points: IndexSet::from([pi]),
            peak_regions: IndexSet::new(),
            info: IndexMap::new(),
        };
        if let Some(r) = &p.region {
            evt.peak_regions.insert(r.clone());
        }
        Self::note_region(&mut evt, p, time);
        p.evented_at = time;
        p.event = Some(evt.id);
        if p.expire_at < time + expire_s * 1000 {
            p.expire_at = time + expire_s * 1000;
        }
        evt
    }

    fn add_point(&mut self, eid: u32, pi: usize, time: i64, expire_s: i64) {
        let Some(ei) = self.ev(eid) else { return };
        let lv = level_of(self.stations[pi].latest);
        let evt = &mut self.events[ei];
        // one station above the level is not enough to raise it (could be noise): another one must already be there
        if evt.level < lv {
            for &q in &evt.points {
                if level_of(self.stations[q].latest) >= lv {
                    evt.level = lv;
                    evt.peak_regions.clear();
                    break;
                }
            }
        }
        let p = &mut self.stations[pi];
        if lv == evt.level {
            if let Some(r) = &p.region {
                evt.peak_regions.insert(r.clone());
            }
        }
        Self::note_region(evt, p, time);
        p.evented_at = time;
        if p.expire_at < time + expire_s * 1000 {
            p.expire_at = time + expire_s * 1000;
        }
        if evt.points.contains(&pi) {
            return;
        }
        p.event = Some(eid);
        evt.points.insert(pi);
    }

    /// `mergeEvent(keep, other)` followed by `dropEvent(other)` (the original always did both together).
    fn merge_and_drop(&mut self, keep: u32, other: u32) {
        let Some(oi) = self.ev(other) else { return };
        let o = self.events.remove(oi); // splice(): the order of the remaining events is kept
        let Some(ki) = self.ev(keep) else { return };
        let evt = &mut self.events[ki];
        for &q in &o.points {
            self.stations[q].event = Some(keep);
            evt.points.insert(q);
        }
        if evt.level < o.level {
            evt.level = o.level;
            evt.peak_regions = o.peak_regions.clone();
        } else if evt.level == o.level {
            for r in &o.peak_regions {
                evt.peak_regions.insert(r.clone());
            }
        }
        for (id, oi) in &o.info {
            match evt.info.get_mut(id) {
                None => {
                    evt.info.insert(id.clone(), oi.clone());
                }
                Some(r) => {
                    r.peak = r.peak.max(oi.peak);
                    r.s = r.s.min(oi.s);
                    r.n = r.n.max(oi.n);
                    r.w = r.w.min(oi.w);
                    r.e = r.e.max(oi.e);
                    r.seen = r.seen.max(oi.seen);
                }
            }
        }
    }

    fn remove_point(&mut self, eid: u32, pi: usize) {
        let Some(ei) = self.ev(eid) else { return };
        if !self.events[ei].points.contains(&pi) {
            return;
        }
        let p = &mut self.stations[pi];
        p.event = None;
        p.expire_at = 0;
        self.events[ei].points.shift_remove(&pi);
    }

    fn check_nearby(&self, a: usize, b: usize, km: f64) -> bool {
        for &p1 in &self.events[a].points {
            for &p2 in &self.events[b].points {
                let (s1, s2) = (&self.stations[p1], &self.stations[p2]);
                if km_between(s1.lat, s1.lon, s2.lat, s2.lon) <= km {
                    return true;
                }
            }
        }
        false
    }

    fn update_confirmation(&mut self, eid: u32) {
        let Some(ei) = self.ev(eid) else { return };
        let (weaker, weak) = (self.cfg.confirm_weaker_points, self.cfg.confirm_weak_points);
        let evt = &mut self.events[ei];
        if evt.confirmed {
            return;
        }
        let n = evt.points.len();
        if (evt.level == 0 && n > weaker) || (evt.level == 1 && n > weak) || evt.level > 1 {
            evt.confirmed = true;
        }
    }

    fn drop_event(&mut self, eid: u32) {
        if let Some(i) = self.ev(eid) {
            self.events.remove(i);
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // ShakeDetectionEngine.ProcessEvents
    // -----------------------------------------------------------------------------------------------------------

    fn process_events(&mut self, time: i64) {
        for i in 0..self.stations.len() {
            // stuck-sensor exclusion: steady shindo >= 3 (5 for an island) while every neighbour is at least 3 lower
            let stuck = {
                let p = &self.stations[i];
                match p.latest {
                    Some(lat) => {
                        p.diff < 1.0
                            && p.event.is_none()
                            && lat >= if p.has_near { 3.0 } else { 5.0 }
                            && (p.avg - lat).abs() <= 1.0
                            && (p.disabled
                                || p.near.iter().all(|n| lat - self.stations[n.idx].latest.unwrap_or(-3.0) >= 3.0))
                    }
                    None => false,
                }
            };
            {
                let p = &mut self.stations[i];
                if stuck {
                    p.disabled = true;
                } else if p.latest.is_some() && p.disabled {
                    p.disabled = false;
                }
                if p.disabled {
                    continue;
                }
            }

            let (diff, latest, event, evented_at, expire_at) = {
                let p = &self.stations[i];
                (p.diff, p.latest, p.event, p.evented_at, p.expire_at)
            };

            if diff < self.cfg.min_diff {
                // not rising: leave the event once its time is up
                if let Some(eid) = event {
                    if evented_at > time || expire_at < time {
                        self.remove_point(eid, i);
                        if let Some(ei) = self.ev(eid) {
                            if self.events[ei].points.is_empty() {
                                self.drop_event(eid);
                            }
                        }
                    }
                }
                continue;
            }
            let Some(latest) = latest else { continue };

            let avail: f64 = self.stations[i]
                .near
                .iter()
                .filter(|n| self.stations[n.idx].valid)
                .map(|n| n.w)
                .fold(0.0, |a, b| a + b);

            // (almost) no neighbours: an island station has to carry the detection alone
            if avail < self.cfg.isolated_weight {
                if diff >= self.cfg.isolated_diff && event.is_none() {
                    let lv = level_of(Some(latest));
                    let mut evt = self.new_event(time, i, self.cfg.expire_s[lv]);
                    evt.confirmed = lv > 1;
                    self.events.push(evt);
                }
                continue;
            }

            let mut involved: Vec<u32> = Vec::new();
            if let Some(e) = event {
                involved.push(e);
            }
            let (mut score, mut penalty, mut contributing) = (0.0f64, 0.0f64, 0u32);
            for n in &self.stations[i].near {
                let q = &self.stations[n.idx];
                if q.disabled || !q.valid {
                    continue;
                }
                if q.diff >= self.cfg.min_diff {
                    score += n.w * (q.diff - self.cfg.score_offset);
                    contributing += 1;
                    if let Some(e) = q.event {
                        involved.push(e);
                    }
                } else {
                    penalty += n.w * self.cfg.no_change_penalty;
                }
            }
            if contributing <= 1 {
                continue; // one rising neighbour could be noise
            }
            if score - penalty < avail * self.cfg.score_ratio {
                continue; // the neighbourhood does not agree
            }

            self.stations[i].evented_at = time;
            let mut unique: Vec<u32> = Vec::new();
            for e in involved {
                if !unique.contains(&e) {
                    unique.push(e);
                }
            }
            let expire_s = self.cfg.expire_s[level_of(Some(latest))];
            if unique.len() > 1 {
                let key = |s: &Self, id: u32| s.ev(id).map(|k| (s.events[k].created_at, s.events[k].id)).unwrap_or((i64::MAX, u32::MAX));
                unique.sort_by_key(|&id| key(self, id));
                let first = unique[0];
                for &other in &unique[1..] {
                    self.merge_and_drop(first, other);
                }
                if self.stations[i].event == Some(first) {
                    continue;
                }
                self.add_point(first, i, time, expire_s);
                self.update_confirmation(first);
                continue;
            }
            if unique.len() == 1 {
                self.add_point(unique[0], i, time, expire_s);
                self.update_confirmation(unique[0]);
                continue;
            }
            if self.stations[i].event.is_none() {
                let evt = self.new_event(time, i, expire_s);
                let id = evt.id;
                self.events.push(evt);
                self.update_confirmation(id);
            }
        }

        // events closer than the (higher level's) merge distance are one event
        let mut order: Vec<(i64, u32)> = self.events.iter().map(|e| (e.created_at, e.id)).collect();
        order.sort();
        for (_, eid) in order {
            if self.ev(eid).is_none() {
                continue;
            }
            let snapshot: Vec<u32> = self.events.iter().map(|e| e.id).collect();
            for e2 in snapshot {
                if e2 == eid {
                    continue;
                }
                let (Some(a), Some(b)) = (self.ev(eid), self.ev(e2)) else { continue };
                if self.events[a].created_at > self.events[b].created_at {
                    continue;
                }
                let km = self.cfg.merge_km[self.events[a].level.max(self.events[b].level)];
                if !self.check_nearby(a, b, km) {
                    continue;
                }
                self.merge_and_drop(eid, e2);
            }
        }
    }

    fn clear_events(&mut self) {
        for st in &mut self.stations {
            st.event = None;
            st.evented_at = 0;
            st.expire_at = 0;
        }
        self.events.clear();
    }

    fn reset_histories(&mut self) {
        for st in &mut self.stations {
            st.hist.clear();
            st.latest = None;
            st.diff = 0.0;
            st.avg = 0.0;
            st.same = false;
            st.disabled = false;
        }
        self.clear_events();
        self.frames = 0;
    }

    // -----------------------------------------------------------------------------------------------------------
    // Output: regions that hold stations of a confirmed event
    // -----------------------------------------------------------------------------------------------------------

    fn box_of(&self, i: &RegionInfo) -> [[f64; 2]; 2] {
        let pad_lat = self.cfg.pad_deg.max((self.cfg.min_span_deg - (i.n - i.s)) / 2.0);
        let pad_lon = self.cfg.pad_deg.max((self.cfg.min_span_deg - (i.e - i.w)) / 2.0);
        [[i.s - pad_lat, i.w - pad_lon], [i.n + pad_lat, i.e + pad_lon]]
    }

    #[allow(clippy::too_many_arguments)]
    fn build_regions(
        &self,
        shown: &[usize],
        max_level: i32,
        peak_only: bool,
        latch: &mut IndexMap<String, f64>,
        time: i64,
    ) -> Vec<RegionOut> {
        let mut by: IndexMap<String, RegionInfo> = IndexMap::new();
        for &ei in shown {
            let evt = &self.events[ei];
            if peak_only && evt.level as i32 != max_level {
                continue;
            }
            let ids: Vec<&String> = if peak_only { evt.peak_regions.iter().collect() } else { evt.info.keys().collect() };
            for id in ids {
                let Some(i) = evt.info.get(id) else { continue };
                match by.get_mut(id) {
                    None => {
                        by.insert(id.clone(), i.clone());
                    }
                    Some(r) => {
                        r.peak = r.peak.max(i.peak);
                        r.s = r.s.min(i.s);
                        r.n = r.n.max(i.n);
                        r.w = r.w.min(i.w);
                        r.e = r.e.max(i.e);
                        r.seen = r.seen.max(i.seen);
                    }
                }
            }
        }
        let mut out = Vec::new();
        for (id, r) in &by {
            let prev = latch.get(id).copied().unwrap_or(f64::NEG_INFINITY);
            let rp = if r.peak.is_finite() { r.peak } else { f64::NEG_INFINITY };
            let peak = rp.max(prev);
            latch.insert(id.clone(), peak);
            let live = time - r.seen <= self.cfg.live_window_ms;
            let all = self.region_stations.get(id).map(|v| v.len()).unwrap_or(0);
            let mut votes = 0usize;
            for &ei in shown {
                let e = &self.events[ei];
                for &q in &e.points {
                    let st = &self.stations[q];
                    if st.region.as_deref() == Some(id.as_str()) && st.event == Some(e.id) {
                        votes += 1;
                    }
                }
            }
            out.push(RegionOut {
                id: id.clone(),
                tier: tier_of(peak),
                cur_tier: if live { tier_of(peak) } else { 0 },
                held: !live,
                peak,
                cls: jma_class(peak).to_string(),
                n_stations: if all != 0 { all } else { votes },
                n_votes: votes,
                level: max_level,
                bounds: self.box_of(r),
            });
        }
        latch.retain(|k, _| by.contains_key(k)); // the peak is per listing
        out.sort_by(|a, b| {
            (b.tier.cmp(&a.tier))
                .then_with(|| diff_order(b.peak - a.peak).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    fn compute_regions(&mut self, time: i64) {
        let shown: Vec<usize> =
            self.events.iter().enumerate().filter(|(_, e)| e.confirmed && !e.points.is_empty()).map(|(i, _)| i).collect();

        // A region's peak must follow what its event stations read NOW, not only what they read in the frame they were
        // detected: a station can be in the event and keep climbing without being "detected" again.
        for &ei in &shown {
            let eid = self.events[ei].id;
            let pts: Vec<usize> = self.events[ei].points.iter().copied().collect();
            for pi in pts {
                let p = &self.stations[pi];
                if p.event != Some(eid) {
                    continue;
                }
                let (Some(region), Some(latest)) = (&p.region, p.latest) else { continue };
                if let Some(i) = self.events[ei].info.get_mut(region) {
                    if latest > i.peak {
                        i.peak = latest;
                    }
                }
            }
        }
        let max_level = shown.iter().map(|&ei| self.events[ei].level as i32).max().unwrap_or(-1);

        // True live maximum: what the strongest station of a confirmed event reads RIGHT NOW. Never latched.
        let mut lm: Option<LiveMax> = None;
        for &ei in &shown {
            let e = &self.events[ei];
            for &pi in &e.points {
                let p = &self.stations[pi];
                let Some(latest) = p.latest else { continue };
                if p.event != Some(e.id) || p.disabled || !latest.is_finite() {
                    continue;
                }
                if lm.as_ref().map_or(true, |m| latest > m.peak) {
                    lm = Some(LiveMax {
                        peak: latest,
                        cls: String::new(),
                        tier: 0,
                        code: p.code.clone(),
                        region: p.region.clone(),
                        lat: p.lat,
                        lon: p.lon,
                    });
                }
            }
        }
        if let Some(m) = &mut lm {
            m.cls = jma_class(m.peak).to_string();
            m.tier = tier_of(m.peak);
        }
        self.live_max = lm;

        // One builder, two listings (peak-level regions of the strongest event(s); every region of every event).
        let mut region_peak = std::mem::take(&mut self.region_peak);
        let mut region_peak_all = std::mem::take(&mut self.region_peak_all);
        let current = self.build_regions(&shown, max_level, self.cfg.peak_level_only, &mut region_peak, time);
        let current_all = self.build_regions(&shown, max_level, false, &mut region_peak_all, time);
        self.region_peak = region_peak;
        self.region_peak_all = region_peak_all;
        self.current = current;
        self.current_all = current_all;

        // JQuake-style grid: every cell of a fixed lat/lon grid that holds stations of a confirmed event.
        struct Cell {
            ix: i64,
            iy: i64,
            peak: f64,
            seen: i64,
            n: usize,
        }
        let g = self.cfg.grid_deg;
        let mut cm: IndexMap<String, Cell> = IndexMap::new();
        for &ei in &shown {
            let e = &self.events[ei];
            for &pi in &e.points {
                let p = &self.stations[pi];
                if p.event != Some(e.id) {
                    continue;
                }
                let ix = (p.lon / g).floor() as i64;
                let iy = (merc_y(p.lat) / g).floor() as i64;
                let c = cm.entry(format!("{ix}:{iy}")).or_insert(Cell { ix, iy, peak: f64::NEG_INFINITY, seen: 0, n: 0 });
                if let Some(l) = p.latest {
                    if l > c.peak {
                        c.peak = l;
                    }
                }
                if p.evented_at > c.seen {
                    c.seen = p.evented_at;
                }
                c.n += 1;
            }
        }
        let mut cells = Vec::new();
        for (key, c) in &cm {
            let prev = self.cell_peak.get(key).copied().unwrap_or(f64::NEG_INFINITY);
            let cp = if c.peak.is_finite() { c.peak } else { f64::NEG_INFINITY };
            let peak = cp.max(prev);
            self.cell_peak.insert(key.clone(), peak);
            cells.push(CellOut {
                id: key.clone(),
                tier: tier_of(peak),
                held: time - c.seen > self.cfg.live_window_ms,
                peak,
                cls: jma_class(peak).to_string(),
                n_votes: c.n,
                bounds: [
                    [inv_merc_y(c.iy as f64 * g), c.ix as f64 * g],
                    [inv_merc_y((c.iy + 1) as f64 * g), (c.ix + 1) as f64 * g],
                ],
                center: [inv_merc_y((c.iy as f64 + 0.5) * g), (c.ix as f64 + 0.5) * g],
            });
        }
        self.cell_peak.retain(|k, _| cm.contains_key(k));
        cells.sort_by(|a, b| {
            (b.tier.cmp(&a.tier)).then_with(|| diff_order(b.peak - a.peak).unwrap_or(std::cmp::Ordering::Equal))
        });
        self.current_cells = cells;
    }

    // -----------------------------------------------------------------------------------------------------------
    // Ingest one kmoni frame
    // -----------------------------------------------------------------------------------------------------------

    fn ingest_internal(&mut self, updates: &[ShindoSample], now: i64, wall: i64) -> bool {
        if !self.enabled || self.stations.is_empty() {
            return false;
        }
        if self.last_tick != 0 && now - self.last_tick < self.cfg.min_tick_ms {
            return false; // duplicate / out-of-order frame
        }
        if self.near_dirty {
            self.setup_near();
        }
        if self.last_tick != 0 && now - self.last_tick > self.cfg.gap_reset_ms {
            self.reset_histories();
            self.region_peak.clear();
            self.region_peak_all.clear();
            self.cell_peak.clear();
        }
        self.last_tick = now;
        self.last_tick_wall = wall;
        self.frames += 1;

        let (mut seen, mut with_shindo, mut offline) = (0usize, 0usize, 0usize);
        for u in updates {
            let Some(&si) = self.by_code.get(&u.code) else { continue };
            seen += 1;
            let v = u.shindo.filter(|v| v.is_finite());
            if u.is_offline || v.is_none() {
                if u.is_offline {
                    offline += 1;
                }
                Self::push_sample(&self.cfg, &mut self.stations[si], None, now);
                continue;
            }
            with_shindo += 1;
            Self::push_sample(&self.cfg, &mut self.stations[si], v, now);
        }
        if seen == 0 {
            return false;
        }

        // --- feed sanity: a broken feed must not look like a quake ---
        let (mut online, mut rising, mut same) = (0usize, 0usize, 0usize);
        for st in &self.stations {
            if st.latest.is_none() {
                continue;
            }
            online += 1;
            if st.diff >= self.cfg.min_diff {
                rising += 1;
            }
            if st.same {
                same += 1;
            }
        }
        if online >= 200 && same as f64 / online as f64 >= self.cfg.stale_unchanged_fraction {
            self.stale_ticks += 1;
        } else {
            self.stale_ticks = 0;
        }
        let mut h = "ok";
        if offline as f64 > seen as f64 * self.cfg.offline_fraction {
            h = "offline";
        } else if with_shindo == 0 {
            self.no_shindo_ticks += 1;
            if self.no_shindo_ticks >= self.cfg.no_shindo_ticks {
                h = "no-shindo";
            }
        } else {
            self.no_shindo_ticks = 0;
        }
        if h == "ok" && online >= 200 && rising as f64 / online as f64 >= self.cfg.mass_rise_fraction {
            h = "anomaly";
        }
        if h == "ok" && self.stale_ticks >= self.cfg.stale_ticks {
            h = "stale";
        }
        self.health = h;

        if h == "ok" && self.frames > self.cfg.warmup_frames {
            self.process_events(now);
        } else if h != "ok" {
            self.clear_events();
        }
        self.compute_regions(now);
        true
    }

    // -----------------------------------------------------------------------------------------------------------
    // Status / snapshots
    // -----------------------------------------------------------------------------------------------------------

    pub fn status(&self, wall: i64) -> Status {
        let mut h = self.health;
        if !self.test_mode && self.enabled {
            let wait = if self.last_tick_wall != 0 {
                wall - self.last_tick_wall > 15000
            } else {
                self.registered_at != 0 && wall - self.registered_at > 30000
            };
            if wait {
                h = "no-feed";
            }
        }
        Status {
            health: h.to_string(),
            stations: self.stations.len(),
            regions: self.region_stations.len(),
            events: self.events.len(),
            enabled: self.enabled,
            test: self.test_mode,
            last_tick: self.last_tick,
        }
    }

    fn signature(&self) -> String {
        let regs: Vec<String> =
            self.current.iter().map(|r| format!("{}:{}:{}:{}:{}", r.id, r.tier, r.cls, r.held as u8, r.n_votes)).collect();
        let all: Vec<String> = self.current_all.iter().map(|r| format!("{}:{}:{}", r.id, r.cls, r.held as u8)).collect();
        let cells: Vec<String> =
            self.current_cells.iter().map(|c| format!("{}:{}:{}:{}", c.id, c.tier, c.cls, c.held as u8)).collect();
        format!(
            "{}|{}|{}|{}|{}",
            self.health,
            self.live_max.as_ref().map(|m| m.cls.as_str()).unwrap_or("-"),
            regs.join(","),
            all.join(","),
            cells.join(",")
        )
    }

    /// The old `emitIfChanged`: true when listeners would have been called.
    fn emit(&mut self, force: bool) -> bool {
        let sig = self.signature();
        if !force && sig == self.last_sig {
            return false;
        }
        self.last_sig = sig;
        true
    }

    fn snapshot_with(&mut self, wall: i64, changed: bool) -> Snapshot {
        self.seq += 1;
        Snapshot {
            seq: self.seq,
            changed,
            regions: self.current.clone(),
            all: self.current_all.clone(),
            cells: self.current_cells.clone(),
            live_max: self.live_max.clone(),
            status: self.status(wall),
        }
    }

    /// The current state without changing anything (`changed` is false).
    pub fn snapshot(&mut self, wall: i64) -> Snapshot {
        self.snapshot_with(wall, false)
    }

    /// Feed one real kmoni frame (`now` = the frame's data time, not its arrival time).
    pub fn ingest(&mut self, updates: &[ShindoSample], now: i64, wall: i64) -> Snapshot {
        if self.test_mode {
            return self.snapshot_with(wall, false); // a synthetic feed owns the detector while a test runs
        }
        let ran = self.ingest_internal(updates, now, wall);
        let changed = ran && self.emit(false);
        self.snapshot_with(wall, changed)
    }

    /// Feed one synthetic frame while a test is running.
    pub fn ingest_test(&mut self, updates: &[ShindoSample], now: i64, wall: i64) -> Snapshot {
        if !self.test_mode {
            return self.snapshot_with(wall, false);
        }
        let ran = self.ingest_internal(updates, now, wall);
        let changed = ran && self.emit(false);
        self.snapshot_with(wall, changed)
    }

    fn clear_output(&mut self) {
        self.region_peak.clear();
        self.region_peak_all.clear();
        self.cell_peak.clear();
        self.current.clear();
        self.current_all.clear();
        self.current_cells.clear();
        self.live_max = None;
    }

    fn reset_state(&mut self, wall: i64) {
        self.reset_histories();
        self.clear_output();
        for st in &mut self.stations {
            st.valid = false;
        }
        self.last_tick = 0;
        self.last_tick_wall = 0;
        self.registered_at = wall;
        self.stale_ticks = 0;
        self.no_shindo_ticks = 0;
        self.health = "init";
    }

    /// Call about once a second. If the feed has died, boxes must not stay on screen forever.
    pub fn sweep(&mut self, wall: i64) -> Snapshot {
        if !self.enabled || self.test_mode || self.last_tick_wall == 0 {
            return self.snapshot_with(wall, false);
        }
        if wall - self.last_tick_wall < self.cfg.feed_dead_ms {
            return self.snapshot_with(wall, false);
        }
        let mut changed = false;
        if !self.events.is_empty() || !self.current.is_empty() || !self.current_cells.is_empty() {
            self.clear_events();
            self.clear_output();
            changed = self.emit(false);
        }
        self.snapshot_with(wall, changed)
    }

    pub fn set_enabled(&mut self, on: bool, wall: i64) -> Snapshot {
        self.enabled = on;
        if !on {
            self.reset_state(wall);
        }
        let changed = self.emit(true);
        self.snapshot_with(wall, changed)
    }

    pub fn begin_test(&mut self, wall: i64) -> Snapshot {
        self.test_mode = true;
        self.reset_state(wall);
        let changed = self.emit(true);
        self.snapshot_with(wall, changed)
    }

    pub fn end_test(&mut self, wall: i64) -> Snapshot {
        if !self.test_mode {
            return self.snapshot_with(wall, false);
        }
        self.test_mode = false;
        self.reset_state(wall);
        let changed = self.emit(true);
        self.snapshot_with(wall, changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_regions() {
        assert_eq!(canonical_region(Some("北海道"), Some("石狩地方中部")).as_deref(), Some("石狩地方中部"));
        assert_eq!(canonical_region(Some("山形県"), Some("村山")).as_deref(), Some("山形県村山"));
        assert_eq!(canonical_region(Some("奈良県"), Some("")).as_deref(), Some("奈良県"));
        assert_eq!(canonical_region(Some("北海道"), Some("利尻島")).as_deref(), Some("北海道利尻礼文"));
        assert_eq!(canonical_region(Some("東京都"), Some("伊豆大島")).as_deref(), Some("伊豆大島"));
        assert_eq!(canonical_region(Some("-"), Some("x")), None);
        assert_eq!(canonical_region(None, None), None);
    }

    #[test]
    fn classes_and_tiers() {
        // the value is rounded to 0.1 BEFORE it is classified, like the original
        assert_eq!(jma_class(0.44), "0");
        assert_eq!(jma_class(0.49), "1"); // 0.49 reads as 0.5
        assert_eq!(jma_class(1.46), "2"); // 1.46 reads as 1.5
        assert_eq!(jma_class(1.44), "1");
        assert_eq!(jma_class(-1.5), "0");
        assert_eq!(jma_class(4.94), "5-");
        assert_eq!(jma_class(4.95), "5+"); // 4.95 reads as 5.0
        assert_eq!(jma_class(6.5), "7");
        assert_eq!(jma_class(f64::NAN), "?");
        assert_eq!(tier_of(5.5), 4);
        assert_eq!(tier_of(0.0), 1);
        assert_eq!(level_of(Some(-2.0)), 0);
        assert_eq!(level_of(Some(4.6)), 4);
        assert_eq!(level_of(None), 0);
    }

    #[test]
    fn a_quiet_feed_detects_nothing() {
        let mut e = ShakeEngine::new(Config::default());
        for i in 0..4 {
            e.register_station(
                &StationReg { code: format!("S{i}"), lat: 35.0 + i as f64 * 0.05, lon: 139.0, region: Some("東京都".into()), sub_region: Some("多摩東部".into()) },
                1,
            );
        }
        for t in 0..30 {
            let ups: Vec<ShindoSample> =
                (0..4).map(|i| ShindoSample { code: format!("S{i}"), shindo: Some(-1.5), is_offline: false }).collect();
            let snap = e.ingest(&ups, 1_000_000 + t * 1000, 1_000_000 + t * 1000);
            assert!(snap.regions.is_empty() && snap.cells.is_empty() && snap.live_max.is_none());
        }
    }
}
