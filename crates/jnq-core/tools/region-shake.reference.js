// --- START OF FILE region-shake.js ---
// JN-Quake region shake detection.
//
// Port of the shake-detection engine of KyoshinEewViewer for ingen (ingen084, MIT licence):
//   src/KyoshinEewViewer.Core/ShakeDetection/ShakeDetectionEngine.cs / ShakeDetectionParameters.cs
//   src/KyoshinEewViewer.Core/Models/KyoshinEvent.cs / RealtimeObservationPoint.cs
//
// How it decides (and why it is NOT "is this station above X?"):
//   * Every station keeps the last ~10 s of its real-time shindo. Its "rise" is newest - oldest of that window, so
//     a noisy urban site that always sits at -0.3 never counts; only a station that is actually going UP does.
//   * A station is "detected" when its neighbours within 60 km agree: each neighbour that is rising adds
//     weight * (rise + 0.8) to a score, each neighbour that is NOT rising subtracts weight * 0.25, and the score must
//     reach 1/3 of the total weight. >= 2 rising neighbours are required. (Weight is 0 at 0 km, 1 at 14 km, 0 at 60 km:
//     stations right next to each other share local vibration, far ones stop correlating.)
//   * A station with (almost) no neighbours - an island - needs a rise of 1.4 on its own.
//   * Detected stations form events that are merged by distance, expire 20-80 s after the last detection (longer for
//     stronger shaking) and are only SHOWN once confirmed (enough stations, or shaking above shindo ~0.5).
//   * A stuck sensor (steady shindo >= 3 while every neighbour is >= 3 lower) is excluded.
// What is listed (ShakeDetectedRegionBuilder.cs): only CONFIRMED events, only the event(s) with the highest level, and
// only the regions where stations reached that peak level (KyoshinEvent.PeakLevelRegions) - not every region a station
// of the event happens to sit in. Set CFG.PEAK_LEVEL_ONLY = false to list every region of every confirmed event instead.
//
// Pure logic, no DOM and no Leaflet (runs under Node too, see region-shake.test.js).
// Input: ingest(updates, frameTimeMs), updates = [{ code, shindo, isOffline }] - the decoded jma_s real-time shindo of
// every station (the kmoni worker's SHINDO_UPDATE) - and the kmoni frame time (data time, not arrival time).
(function (root) {
    'use strict';

    const CFG = {
        // ---- ShakeDetectionParameters.cs defaults ----
        MAX_SEARCH_KM: 60,            // neighbours considered
        PEAK_WEIGHT_KM: 14,           // distance of maximum weight
        ISOLATED_WEIGHT: 1,           // total neighbour weight below this = isolated (island) station
        ISOLATED_DIFF: 1.4,           // rise an isolated station needs on its own
        SCORE_RATIO: 0.333333,        // score threshold = total valid neighbour weight * this
        SCORE_OFFSET: -0.8,           // a rising neighbour counts weight * (rise - SCORE_OFFSET)
        MIN_DIFF: 0.2,                // minimum rise over the window for a station to count as "rising"
        NO_CHANGE_PENALTY: 0.25,      // a non-rising neighbour subtracts weight * this
        MAX_NEAR: 50,
        MERGE_KM: [90, 130, 180, 250, 250],   // events closer than this merge, by (higher) level Weaker..Stronger
        EXPIRE_S: [20, 30, 40, 70, 80],       // a detected station stays in its event this long, by level
        CONFIRM_WEAKER_POINTS: 4,     // level Weaker needs MORE than this many stations to be shown
        CONFIRM_WEAK_POINTS: 3,       // level Weak needs MORE than this many
        HISTORY: 10,                  // samples per station
        // ---- JN-Quake additions (not in KyoshinEewViewer) ----
        HISTORY_MAX_AGE_MS: 12000,    // frames can be skipped, so also cap the window by data time
        WARMUP_FRAMES: 10,            // no detection until every station has a full window (start-up / after a gap)
        GAP_RESET_MS: 15000,          // a feed gap longer than this wipes histories and events
        MIN_TICK_MS: 500,             // ignore a frame less than this after the previous one (duplicate)
        FEED_DEAD_MS: 15000,          // no frame for this long: drop all events
        LIVE_WINDOW_MS: 10000,        // a region/cell is "live" (blinking) if a station of it was detected this recently, else "held"
        MASS_RISE_FRACTION: 0.7,      // this share of all stations rising at once = broken decode, not a quake
        // Frozen feed = EVERY station identical to the previous second, 15 s in a row. (Not "most": real K-MONI values come from
        // quantised GIF colours, so on a quiet day ~98% of stations legitimately repeat their value every second.)
        STALE_UNCHANGED_FRACTION: 1.0, STALE_TICKS: 15,
        NO_SHINDO_TICKS: 5, OFFLINE_FRACTION: 0.6,
        GRID_DEG: 1.0,                // JQuake-style map grid for getCells(): SQUARE cells, GRID_DEG wide and tall in Web-Mercator space (1:1 on screen at every latitude, one shared lattice so neighbours join edge to edge)
        PEAK_LEVEL_ONLY: true,        // list only the peak-level regions of the strongest event(s), like KyoshinEewViewer
        PAD_DEG: 0.10, MIN_SPAN_DEG: 0.30                     // map box padding / minimum size
    };

    // ------------------------------------------------------------------------------------------
    // Station -> JMA region label. The kmoni point list gives { region: prefecture, sub_region } and its sub_region
    // values are the JMA shindo sub-areas ("村山", "能登", "２３区" ...). JMA's own names put the prefecture in front,
    // except for Hokkaido and a few islands.
    // ------------------------------------------------------------------------------------------
    // Checked against the JMA 地震情報／細分区域 polygons (every station's coordinates tested against them, tools/ + test/):
    // the kmoni list files Rishiri/Rebun/Okushiri under their own sub_region, and JMA treats those as their OWN regions
    // (北海道利尻礼文, 北海道奥尻島), not parts of 宗谷地方北部 / 檜山地方. 淡路島 is 兵庫県淡路島 (prefix kept).
    const MERGE = { '利尻島': '北海道利尻礼文', '礼文島': '北海道利尻礼文', '奥尻島': '北海道奥尻島' };
    const BARE = new Set(['三宅島', '伊豆大島', '八丈島', '新島']);

    function canonicalRegion(prefecture, sub) {
        const p = String(prefecture == null ? '' : prefecture).trim();
        const s = String(sub == null ? '' : sub).trim();
        if (!p || p === '-') return null;                  // the 6 "平塚ST" research sensors have no region
        if (!s) return p;                                  // 奈良県 has no sub-areas
        if (MERGE[s]) return MERGE[s];
        if (p === '北海道' || BARE.has(s)) return s;
        return p + s;
    }

    // English names for the regions that regions.js does not cover (looked up after regions.js).
    const EN = {
        '三宅島': 'Miyakejima', '伊豆大島': 'Izu Oshima', '八丈島': 'Hachijojima', '新島': 'Niijima',
        '兵庫県北部': 'Northern Hyogo', '山口県中部': 'Central Yamaguchi',
        '宗谷地方南部': 'Southern Soya', '留萌地方中北部': 'Central-Northern Rumoi', '留萌地方南部': 'Southern Rumoi',
        '胆振地方西部': 'Western Iburi', '島根県隠岐': 'Oki, Shimane', '新潟県佐渡': 'Sado, Niigata',
        '沖縄県久米島': 'Kumejima, Okinawa', '沖縄県宮古島': 'Miyakojima, Okinawa',
        '沖縄県本島中南部': 'Central-Southern Okinawa Island', '沖縄県本島北部': 'Northern Okinawa Island',
        '沖縄県石垣島': 'Ishigakijima, Okinawa', '沖縄県西表島': 'Iriomotejima, Okinawa',
        '長崎県五島': 'Goto, Nagasaki', '長崎県壱岐': 'Iki, Nagasaki', '長崎県対馬': 'Tsushima, Nagasaki',
        '鹿児島県奄美北部': 'Northern Amami, Kagoshima', '鹿児島県奄美南部': 'Southern Amami, Kagoshima',
        '鹿児島県屋久島': 'Yakushima, Kagoshima', '鹿児島県甑島': 'Koshikijima, Kagoshima',
        '鹿児島県種子島': 'Tanegashima, Kagoshima',
        '北海道利尻礼文': 'Rishiri & Rebun', '北海道奥尻島': 'Okushiri', '兵庫県淡路島': 'Awaji Island, Hyogo'
    };

    // ------------------------------------------------------------------------------------------
    // Scale helpers
    // ------------------------------------------------------------------------------------------
    // Display tier of a region from its peak real-time shindo (1 light, 2 shaking, 3 strong, 4 severe).
    // The displayed value is rounded to 0.1 BEFORE it is classified, like t0729's kyoshin-monitor decoder does
    // (round(shindo, 1)): a station at 1.46 reads as 1.5 = class 2. Detection itself keeps using the raw values.
    function r1(v) { return Math.round(v * 10 + 1e-9) / 10; }
    function tierOf(v) {
        if (!Number.isFinite(v)) return 1;
        v = r1(v);
        return v >= 5.5 ? 4 : v >= 3.5 ? 3 : v >= 1.5 ? 2 : 1;
    }

    // Real-time shindo -> JMA class label used by the rest of the UI ('0'..'7', '5-', '5+', ...)
    function jmaClass(v) {
        if (!Number.isFinite(v)) return '?';
        v = r1(v);
        if (v < 0.5) return '0';
        if (v < 1.5) return '1';
        if (v < 2.5) return '2';
        if (v < 3.5) return '3';
        if (v < 4.5) return '4';
        if (v < 5.0) return '5-';
        if (v < 5.5) return '5+';
        if (v < 6.0) return '6-';
        if (v < 6.5) return '6+';
        return '7';
    }

    // KyoshinEventLevel: 0 Weaker (< -1), 1 Weak (< 0.5), 2 Medium (< 2.5), 3 Strong (< 4.5), 4 Stronger
    function levelOf(v) {
        if (v === null || v === undefined || !Number.isFinite(v)) return 0;
        return v > 4.5 ? 4 : v > 2.5 ? 3 : v > 0.5 ? 2 : v > -1 ? 1 : 0;
    }

    function kmBetween(aLat, aLon, bLat, bLon) {
        const d2r = Math.PI / 180, dl = (bLat - aLat) * d2r, dn = (bLon - aLon) * d2r;
        const h = Math.sin(dl / 2) ** 2 + Math.cos(aLat * d2r) * Math.cos(bLat * d2r) * Math.sin(dn / 2) ** 2;
        return 2 * 6371 * Math.asin(Math.min(1, Math.sqrt(h)));
    }

    // Web-Mercator "y in degrees". Equal steps of this are equal HEIGHTS on the map, exactly like equal steps of longitude are
    // equal widths - so a cell GRID_DEG x GRID_DEG in (lon, mercY) is a true 1:1 square wherever it is.
    function mercY(lat) { return Math.log(Math.tan(Math.PI / 4 + lat * Math.PI / 360)) * 180 / Math.PI; }
    function invMercY(y) { return (2 * Math.atan(Math.exp(y * Math.PI / 180)) - Math.PI / 2) * 180 / Math.PI; }

    function distanceWeight(km) {
        if (km <= CFG.PEAK_WEIGHT_KM) return km / CFG.PEAK_WEIGHT_KM;
        return (CFG.MAX_SEARCH_KM - km) / (CFG.MAX_SEARCH_KM - CFG.PEAK_WEIGHT_KM);
    }

    // ------------------------------------------------------------------------------------------
    // State
    // ------------------------------------------------------------------------------------------
    const stations = new Map();   // code -> station (RealtimeObservationPoint)
    const regionStations = new Map();   // region id -> [station]
    const listeners = [];
    let events = [];              // KyoshinEvent[]
    let current = [];             // regions shown right now (getRegions)
    let currentCells = [];        // map grid cells shown right now (getCells)
    let currentAll = [];          // EVERY region of every confirmed event, each with its own peak (getAllRegions - the side panel list)
    let liveMax = null;           // strongest CURRENT reading among the stations of confirmed events (getLiveMax) - not latched
    const regionPeakAll = new Map();
    const cellPeak = new Map();   // cell key -> peak shindo latched while the cell stays listed
    const regionPeak = new Map(); // region id -> peak shindo latched while the region stays listed
    let nearDirty = true, enabled = true, testMode = false;
    let lastTick = 0, lastTickWall = 0, registeredAt = 0, frames = 0;
    let health = 'init', noShindoTicks = 0, staleTicks = 0, warnedNoShindo = false, lastSig = '', evtSeq = 0;

    function registerStation(s) {
        if (!s || !s.code) return null;
        if (!registeredAt) registeredAt = Date.now();
        const id = canonicalRegion(s.region, s.subRegion);
        const lat = Number(s.lat), lon = Number(s.lon);
        if (!Number.isFinite(lat) || !Number.isFinite(lon)) return null;
        if (stations.has(s.code)) return id;
        const st = {
            code: s.code, lat, lon, region: id,
            hist: [], latest: null, diff: 0, avg: 0, same: false, valid: false,   // RealtimeObservationPoint
            disabled: false, event: null, eventedAt: 0, expireAt: 0,
            near: [], hasNear: false
        };
        stations.set(s.code, st);
        if (id) { let a = regionStations.get(id); if (!a) regionStations.set(id, a = []); a.push(st); }
        nearDirty = true;
        return id;
    }

    // SetupNearPoints: the (up to) 50 closest stations within 60 km, with their distance weight.
    function setupNear() {
        const list = [...stations.values()];
        const latSpan = CFG.MAX_SEARCH_KM / 111 + 0.01;
        for (const p of list) {
            const lonSpan = latSpan / Math.max(0.2, Math.cos(p.lat * Math.PI / 180));
            const cand = [];
            for (const q of list) {
                if (q === p || Math.abs(q.lat - p.lat) > latSpan || Math.abs(q.lon - p.lon) > lonSpan) continue;
                const d = kmBetween(p.lat, p.lon, q.lat, q.lon);
                if (d < CFG.MAX_SEARCH_KM) cand.push({ p: q, d, w: distanceWeight(d) });
            }
            cand.sort((a, b) => a.d - b.d);
            p.near = cand.slice(0, CFG.MAX_NEAR);
            p.hasNear = p.near.length > 0;
        }
        nearDirty = false;
    }

    // RealtimeObservationPoint.LatestIntensity setter: push a sample, then
    //   rise = newest valid - oldest valid in the window,  average = sum / HISTORY (empty slots count as 0).
    function pushSample(p, v, t) {
        p.same = (v !== null && p.latest === v);
        p.hist.push({ t, v });
        while (p.hist.length > CFG.HISTORY) p.hist.shift();
        while (p.hist.length > 1 && t - p.hist[0].t > CFG.HISTORY_MAX_AGE_MS) p.hist.shift();
        p.latest = v;
        let newest = null, oldest = null, total = 0;
        for (let i = p.hist.length - 1; i >= 0; i--) {
            const x = p.hist[i].v;
            if (x === null) continue;
            if (newest === null) newest = x;
            oldest = x; total += x;
        }
        p.diff = newest === null ? 0 : newest - oldest;
        p.avg = total / CFG.HISTORY;
        if (v !== null) p.valid = true;
    }

    // ------------------------------------------------------------------------------------------
    // KyoshinEvent
    // ------------------------------------------------------------------------------------------
    // evt.peakRegions = KyoshinEvent.PeakLevelRegions: regions of stations that sat at the event's current level.
    // evt.info = per-region details for the display (peak shindo, bounding box of its stations, last detection time).
    function noteRegion(evt, p, time) {
        if (!p.region) return;
        let r = evt.info.get(p.region);
        if (!r) evt.info.set(p.region, r = { peak: -Infinity, s: p.lat, n: p.lat, w: p.lon, e: p.lon, seen: 0 });
        if (p.latest !== null && p.latest > r.peak) r.peak = p.latest;
        r.s = Math.min(r.s, p.lat); r.n = Math.max(r.n, p.lat); r.w = Math.min(r.w, p.lon); r.e = Math.max(r.e, p.lon);
        r.seen = time;
    }
    function newEvent(time, p, expireS) {
        const evt = { id: ++evtSeq, createdAt: time, level: levelOf(p.latest), confirmed: false, points: new Set([p]),
                      peakRegions: new Set(), info: new Map() };
        if (p.region) evt.peakRegions.add(p.region);
        noteRegion(evt, p, time);
        p.eventedAt = time;
        p.event = evt;                                    // (KEVI sets this at the call site)
        if (p.expireAt < time + expireS * 1000) p.expireAt = time + expireS * 1000;
        return evt;
    }
    function addPoint(evt, p, time, expireS) {
        const lv = levelOf(p.latest);
        // one station above the level is not enough to raise it (could be noise): another one must already be there
        if (evt.level < lv) {
            for (const q of evt.points) {
                if (levelOf(q.latest) >= lv) { evt.level = lv; evt.peakRegions.clear(); break; }
            }
        }
        if (lv === evt.level && p.region) evt.peakRegions.add(p.region);
        noteRegion(evt, p, time);
        p.eventedAt = time;
        if (p.expireAt < time + expireS * 1000) p.expireAt = time + expireS * 1000;
        if (evt.points.has(p)) return;
        p.event = evt;
        evt.points.add(p);
    }
    function mergeEvent(evt, other) {
        for (const q of other.points) { q.event = evt; evt.points.add(q); }
        if (evt.level < other.level) { evt.level = other.level; evt.peakRegions = new Set(other.peakRegions); }
        else if (evt.level === other.level) for (const r of other.peakRegions) evt.peakRegions.add(r);
        for (const [id, o] of other.info) {
            const r = evt.info.get(id);
            if (!r) { evt.info.set(id, { ...o }); continue; }
            r.peak = Math.max(r.peak, o.peak); r.s = Math.min(r.s, o.s); r.n = Math.max(r.n, o.n);
            r.w = Math.min(r.w, o.w); r.e = Math.max(r.e, o.e); r.seen = Math.max(r.seen, o.seen);
        }
        other.points = new Set();
    }
    function removePoint(evt, p) {
        if (!evt.points.has(p)) return;
        p.event = null; p.expireAt = 0;
        evt.points.delete(p);
    }
    function checkNearby(a, b, km) {
        for (const p1 of a.points) for (const p2 of b.points) {
            if (kmBetween(p1.lat, p1.lon, p2.lat, p2.lon) <= km) return true;
        }
        return false;
    }
    function updateConfirmation(evt) {
        if (evt.confirmed) return;
        const n = evt.points.size;
        if ((evt.level <= 0 && n > CFG.CONFIRM_WEAKER_POINTS) || (evt.level === 1 && n > CFG.CONFIRM_WEAK_POINTS) || evt.level > 1) evt.confirmed = true;
    }
    function dropEvent(evt) { const i = events.indexOf(evt); if (i >= 0) events.splice(i, 1); }

    // ------------------------------------------------------------------------------------------
    // ShakeDetectionEngine.ProcessEvents
    // ------------------------------------------------------------------------------------------
    function processEvents(time) {
        const pts = [...stations.values()];
        for (const p of pts) {
            // stuck-sensor exclusion: steady shindo >= 3 (5 for an island) while every neighbour is at least 3 lower
            if (p.latest !== null && p.diff < 1 && p.event === null &&
                p.latest >= (p.hasNear ? 3 : 5) && Math.abs(p.avg - p.latest) <= 1 &&
                (p.disabled || p.near.every(n => p.latest - (n.p.latest === null ? -3 : n.p.latest) >= 3))) {
                p.disabled = true;
            } else if (p.latest !== null && p.disabled) {
                p.disabled = false;
            }
            if (p.disabled) continue;

            if (p.diff < CFG.MIN_DIFF) {
                // not rising: leave the event once its time is up
                if (p.event && (p.eventedAt > time || p.expireAt < time)) {
                    const evt = p.event;
                    removePoint(evt, p);
                    if (evt.points.size <= 0) dropEvent(evt);
                }
                continue;
            }
            if (p.latest === null) continue;

            let avail = 0;
            for (const n of p.near) if (n.p.valid) avail += n.w;

            // (almost) no neighbours: an island station has to carry the detection alone
            if (avail < CFG.ISOLATED_WEIGHT) {
                if (p.diff >= CFG.ISOLATED_DIFF && p.event === null) {
                    const lv = levelOf(p.latest);
                    const evt = newEvent(time, p, CFG.EXPIRE_S[lv]);
                    evt.confirmed = lv > 1;
                    events.push(evt);
                }
                continue;
            }

            const involved = [];
            if (p.event) involved.push(p.event);
            let score = 0, penalty = 0, contributing = 0;
            for (const n of p.near) {
                const q = n.p;
                if (q.disabled || !q.valid) continue;
                if (q.diff >= CFG.MIN_DIFF) {
                    score += n.w * (q.diff - CFG.SCORE_OFFSET);
                    contributing++;
                    if (q.event) involved.push(q.event);
                } else {
                    penalty += n.w * CFG.NO_CHANGE_PENALTY;
                }
            }
            if (contributing <= 1) continue;                          // one rising neighbour could be noise
            if (score - penalty < avail * CFG.SCORE_RATIO) continue;  // the neighbourhood does not agree

            p.eventedAt = time;
            const unique = [...new Set(involved)];
            const expireS = CFG.EXPIRE_S[levelOf(p.latest)];
            if (unique.length > 1) {
                unique.sort((a, b) => a.createdAt - b.createdAt || a.id - b.id);
                const first = unique[0];
                for (let i = 1; i < unique.length; i++) { mergeEvent(first, unique[i]); dropEvent(unique[i]); }
                if (p.event === first) continue;
                addPoint(first, p, time, expireS);
                updateConfirmation(first);
                continue;
            }
            if (unique.length === 1) {
                addPoint(unique[0], p, time, expireS);
                updateConfirmation(unique[0]);
                continue;
            }
            if (p.event === null) {
                const evt = newEvent(time, p, expireS);
                events.push(evt);
                updateConfirmation(evt);
            }
        }

        // events closer than the (higher level's) merge distance are one event
        for (const evt of [...events].sort((a, b) => a.createdAt - b.createdAt || a.id - b.id)) {
            if (!events.includes(evt)) continue;
            for (const evt2 of [...events]) {
                if (evt2 === evt || evt.createdAt > evt2.createdAt) continue;
                const km = CFG.MERGE_KM[Math.max(evt.level, evt2.level)];
                if (!checkNearby(evt, evt2, km)) continue;
                mergeEvent(evt, evt2);
                dropEvent(evt2);
            }
        }
    }

    function clearEvents() {
        for (const st of stations.values()) { st.event = null; st.eventedAt = 0; st.expireAt = 0; }
        events = [];
    }
    function resetHistories() {
        for (const st of stations.values()) { st.hist = []; st.latest = null; st.diff = 0; st.avg = 0; st.same = false; st.disabled = false; }
        clearEvents();
        frames = 0;
    }

    // ------------------------------------------------------------------------------------------
    // Output: regions that hold stations of a confirmed event
    // ------------------------------------------------------------------------------------------
    function boxOf(i) {
        const padLat = Math.max(CFG.PAD_DEG, (CFG.MIN_SPAN_DEG - (i.n - i.s)) / 2);
        const padLon = Math.max(CFG.PAD_DEG, (CFG.MIN_SPAN_DEG - (i.e - i.w)) / 2);
        return [[i.s - padLat, i.w - padLon], [i.n + padLat, i.e + padLon]];
    }

    function computeRegions(time) {
        const shown = events.filter(e => e.confirmed && e.points.size > 0);
        // A region's peak must follow what its event stations read NOW, not only what they read in the frame they were
        // detected: a station can be in the event and keep climbing without being "detected" again.
        for (const evt of shown) for (const p of evt.points) {
            if (p.event !== evt || !p.region || p.latest === null) continue;
            const i = evt.info.get(p.region);
            if (i && p.latest > i.peak) i.peak = p.latest;
        }
        let maxLevel = -1;
        for (const e of shown) if (e.level > maxLevel) maxLevel = e.level;

        // True live maximum: what the strongest station of a confirmed event reads RIGHT NOW (this frame). Unlike the region
        // peaks below it is never latched, so it falls as soon as the shaking does. Stations outside a confirmed event do not
        // count (one noisy/stuck sensor is not a tremor - that is what the detector is for).
        let lm = null;
        for (const evt of shown) for (const p of evt.points) {
            if (p.event !== evt || p.disabled || p.latest === null || !Number.isFinite(p.latest)) continue;
            if (!lm || p.latest > lm.peak) lm = { peak: p.latest, code: p.code, region: p.region || null, lat: p.lat, lon: p.lon };
        }
        if (lm) { lm.cls = jmaClass(lm.peak); lm.tier = tierOf(lm.peak); }
        liveMax = lm;

        // One builder, two listings: the peak-level regions of the strongest event(s) (KyoshinEewViewer's list, used for the map
        // overlay) and EVERY region of every confirmed event with its own peak (the side panel: 2, 1, 1, 0, 0 ... strongest first).
        const build = (peakOnly, latch) => {
            const by = new Map();    // region id -> merged info
            for (const evt of shown) {
                if (peakOnly && evt.level !== maxLevel) continue;
                const ids = peakOnly ? evt.peakRegions : evt.info.keys();
                for (const id of ids) {
                    const i = evt.info.get(id);
                    if (!i) continue;
                    const r = by.get(id);
                    if (!r) by.set(id, { ...i });
                    else {
                        r.peak = Math.max(r.peak, i.peak); r.s = Math.min(r.s, i.s); r.n = Math.max(r.n, i.n);
                        r.w = Math.min(r.w, i.w); r.e = Math.max(r.e, i.e); r.seen = Math.max(r.seen, i.seen);
                    }
                }
            }
            const out = [];
            for (const [id, r] of by) {
                const prev = latch.get(id);
                const peak = Math.max(Number.isFinite(r.peak) ? r.peak : -Infinity, prev === undefined ? -Infinity : prev);
                latch.set(id, peak);
                const live = time - r.seen <= CFG.LIVE_WINDOW_MS;
                const all = regionStations.get(id) || [];
                let votes = 0;
                for (const e of shown) for (const q of e.points) if (q.region === id && q.event === e) votes++;
                out.push({
                    id, tier: tierOf(peak), curTier: live ? tierOf(peak) : 0, held: !live,
                    peak, cls: jmaClass(peak), nStations: all.length || votes, nVotes: votes,
                    level: maxLevel, bounds: boxOf(r)
                });
            }
            for (const id of [...latch.keys()]) if (!by.has(id)) latch.delete(id);   // the peak is per listing
            out.sort((a, b) => b.tier - a.tier || b.peak - a.peak || (a.id < b.id ? -1 : 1));
            return out;
        };
        current = build(CFG.PEAK_LEVEL_ONLY, regionPeak);
        currentAll = build(false, regionPeakAll);

        // JQuake-style grid: every cell of a fixed lat/lon grid that holds stations of a confirmed event, coloured by the
        // strongest station in it. (Unlike the region list this is NOT limited to the peak level: the whole shaken area shows.)
        const cm = new Map();
        for (const evt of shown) {
            for (const p of evt.points) {
                if (p.event !== evt) continue;
                const ix = Math.floor(p.lon / CFG.GRID_DEG), iy = Math.floor(mercY(p.lat) / CFG.GRID_DEG), key = ix + ':' + iy;
                let c = cm.get(key);
                if (!c) cm.set(key, c = { ix, iy, peak: -Infinity, seen: 0, n: 0 });
                if (p.latest !== null && p.latest > c.peak) c.peak = p.latest;
                if (p.eventedAt > c.seen) c.seen = p.eventedAt;
                c.n++;
            }
        }
        const cells = [];
        for (const [key, c] of cm) {
            const prev = cellPeak.get(key);
            const peak = Math.max(Number.isFinite(c.peak) ? c.peak : -Infinity, prev === undefined ? -Infinity : prev);
            cellPeak.set(key, peak);
            cells.push({
                id: key, tier: tierOf(peak), held: time - c.seen > CFG.LIVE_WINDOW_MS,
                peak, cls: jmaClass(peak), nVotes: c.n,
                bounds: [[invMercY(c.iy * CFG.GRID_DEG), c.ix * CFG.GRID_DEG], [invMercY((c.iy + 1) * CFG.GRID_DEG), (c.ix + 1) * CFG.GRID_DEG]],
                center: [invMercY((c.iy + 0.5) * CFG.GRID_DEG), (c.ix + 0.5) * CFG.GRID_DEG]
            });
        }
        for (const key of [...cellPeak.keys()]) if (!cm.has(key)) cellPeak.delete(key);
        cells.sort((a, b) => b.tier - a.tier || b.peak - a.peak);
        currentCells = cells;
    }

    // ------------------------------------------------------------------------------------------
    // Ingest one kmoni frame
    // ------------------------------------------------------------------------------------------
    function pickShindo(u) {
        if (!u) return NaN;
        const v = typeof u.shindo === 'number' ? u.shindo : (typeof u.shindo === 'string' ? parseFloat(u.shindo) : NaN);
        return Number.isFinite(v) ? v : NaN;
    }

    function ingestInternal(updates, now) {
        if (!enabled || !Array.isArray(updates) || !stations.size) return false;
        if (lastTick && now - lastTick < CFG.MIN_TICK_MS) return false;            // duplicate / out-of-order frame
        if (nearDirty) setupNear();
        if (lastTick && now - lastTick > CFG.GAP_RESET_MS) { resetHistories(); regionPeak.clear(); regionPeakAll.clear(); cellPeak.clear(); }
        lastTick = now; lastTickWall = Date.now();
        frames++;

        let seen = 0, withShindo = 0, offline = 0;
        for (const u of updates) {
            const st = stations.get(u && u.code);
            if (!st) continue;
            seen++;
            const v = pickShindo(u);
            if (u.isOffline || Number.isNaN(v)) { if (u.isOffline) offline++; pushSample(st, null, now); continue; }
            withShindo++;
            pushSample(st, v, now);
        }
        if (!seen) return false;

        // --- feed sanity: a broken feed must not look like a quake ---
        let online = 0, rising = 0, same = 0;
        for (const st of stations.values()) {
            if (st.latest === null) continue;
            online++;
            if (st.diff >= CFG.MIN_DIFF) rising++;
            if (st.same) same++;
        }
        if (online >= 200 && same / online >= CFG.STALE_UNCHANGED_FRACTION) staleTicks++; else staleTicks = 0;
        let h = 'ok';
        if (offline > seen * CFG.OFFLINE_FRACTION) h = 'offline';
        else if (withShindo === 0) { noShindoTicks++; if (noShindoTicks >= CFG.NO_SHINDO_TICKS) h = 'no-shindo'; }
        else noShindoTicks = 0;
        if (h === 'ok' && online >= 200 && rising / online >= CFG.MASS_RISE_FRACTION) h = 'anomaly';
        if (h === 'ok' && staleTicks >= CFG.STALE_TICKS) h = 'stale';
        health = h;
        if (h === 'no-shindo' && !warnedNoShindo) {
            warnedNoShindo = true;
            try { console.warn('[RegionShake] kmoni updates carry no numeric `shindo`: the worker must send the decoded jma_s value for every station.'); } catch (e) {}
        }

        if (h === 'ok' && frames > CFG.WARMUP_FRAMES) processEvents(now);
        else if (h !== 'ok') clearEvents();
        computeRegions(now);
        emitIfChanged();
        return true;
    }

    function ingest(updates, now) {
        if (testMode) return false;                       // synthetic feed owns the detector while a test runs
        return ingestInternal(updates, now == null ? Date.now() : now);
    }
    function ingestTest(updates, now) {
        if (!testMode) return false;
        return ingestInternal(updates, now == null ? Date.now() : now);
    }

    // ------------------------------------------------------------------------------------------
    // Status / change notification
    // ------------------------------------------------------------------------------------------
    function getRegions() { return current.slice(); }
    function getAllRegions() { return currentAll.slice(); }
    function getCells() { return currentCells.slice(); }
    // { peak, cls, tier, code, region, lat, lon } of the strongest current reading among confirmed-event stations, null when none.
    function getLiveMax() { return liveMax ? { ...liveMax } : null; }

    function status() {
        let h = health;
        if (!testMode && enabled) {
            const wait = lastTickWall ? Date.now() - lastTickWall > 15000 : (registeredAt && Date.now() - registeredAt > 30000);
            if (wait) h = 'no-feed';
        }
        return { health: h, stations: stations.size, regions: regionStations.size, events: events.length, enabled, test: testMode, lastTick };
    }

    function signature() {
        return health + '|' + (liveMax ? liveMax.cls : '-') + '|' + current.map(r => `${r.id}:${r.tier}:${r.cls}:${r.held ? 1 : 0}:${r.nVotes}`).join(',') +
               '|' + currentAll.map(r => `${r.id}:${r.cls}:${r.held ? 1 : 0}`).join(',') +
               '|' + currentCells.map(c => `${c.id}:${c.tier}:${c.cls}:${c.held ? 1 : 0}`).join(',');
    }
    function emitIfChanged(force) {
        const sig = signature();
        if (!force && sig === lastSig) return;
        lastSig = sig;
        const regs = getRegions(), st = status();
        listeners.forEach(fn => { try { fn(regs, st); } catch (e) { console.error('RegionShake listener failed:', e); } });
    }

    function resetState() {
        resetHistories();
        regionPeak.clear(); regionPeakAll.clear(); cellPeak.clear(); current = []; currentAll = []; currentCells = []; liveMax = null;
        for (const st of stations.values()) st.valid = false;
        lastTick = 0; lastTickWall = 0; registeredAt = Date.now(); staleTicks = 0; noShindoTicks = 0; health = 'init';
    }

    // Call about once a second. If the feed has died, boxes must not stay on screen forever.
    function sweep() {
        if (!enabled || testMode || !lastTickWall) return;
        if (Date.now() - lastTickWall < CFG.FEED_DEAD_MS) return;
        if (events.length || current.length || currentCells.length) { clearEvents(); regionPeak.clear(); regionPeakAll.clear(); cellPeak.clear(); current = []; currentAll = []; currentCells = []; liveMax = null; emitIfChanged(); }
    }

    function setEnabled(on) {
        enabled = !!on;
        if (!enabled) resetState();
        emitIfChanged(true);
    }
    function beginTest() { testMode = true; resetState(); emitIfChanged(true); }
    function endTest() {
        if (!testMode) return;
        testMode = false;
        resetState();
        emitIfChanged(true);
    }

    const api = {
        CFG, canonicalRegion, englishName: id => EN[id] || null, tierOf, jmaClass, levelOf,
        registerStation, ingest, ingestTest, sweep, getRegions, getAllRegions, getCells, getLiveMax, status, setEnabled, beginTest, endTest,
        onChange: fn => { if (typeof fn === 'function') listeners.push(fn); },
        isReady: () => stations.size > 0,
        isEnabled: () => enabled, isTest: () => testMode,
        getStations: () => [...stations.values()].map(s => ({ code: s.code, lat: s.lat, lon: s.lon, region: s.region })),
        regionIds: () => [...regionStations.keys()],
        _stations: stations
    };
    root.RegionShake = api;
    if (typeof module === 'object' && module && module.exports) module.exports = api;

})(typeof globalThis !== 'undefined' ? globalThis : (typeof window !== 'undefined' ? window : this));