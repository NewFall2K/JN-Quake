// Generates the golden files the Rust tests replay. Runs the ORIGINAL JavaScript (the *.reference.js files, copied
// unchanged from the Electron build) and records what it does, so the Rust port can be proven equivalent.
//
//   node tools/gen-golden.js        (from crates/jnq-core)
//
'use strict';
const fs = require('fs'), path = require('path'), vm = require('vm'), zlib = require('zlib');
const ROOT = path.resolve(__dirname, '..', '..', '..');
const OUT = path.resolve(__dirname, '..', 'tests', 'golden');
fs.mkdirSync(OUT, { recursive: true });

// deterministic PRNG so the golden files are reproducible
function mulberry32(a) { return function () { a |= 0; a = a + 0x6D2B79F5 | 0; let t = Math.imul(a ^ a >>> 15, 1 | a); t = t + Math.imul(t ^ t >>> 7, 61 | t) ^ t; return ((t ^ t >>> 14) >>> 0) / 4294967296; }; }
const rnd = mulberry32(20261124);
const gz = (name, obj) => { const b = zlib.gzipSync(JSON.stringify(obj), { level: 9 }); fs.writeFileSync(path.join(OUT, name), b); console.log(name.padEnd(28), (b.length / 1024).toFixed(0) + ' KiB'); };

// ---------------------------------------------------------------------------------------------------------------
// A. K-MONI colour math, straight from the original worker source
// ---------------------------------------------------------------------------------------------------------------
{
    const src = fs.readFileSync(path.join(__dirname, 'kmoni-worker.reference.js'), 'utf8');
    const ctx = vm.createContext({ self: {}, postMessage() {}, fetch() {}, setTimeout() {}, console, OffscreenCanvas: function () {} });
    const W = vm.runInContext(src + '\n;({ color2position, pgaColor, parseFrameTime, SCALES })', ctx);

    const hsv = (h, s, v) => { const f = n => { const k = (n + h / 60) % 6; return v - v * s * Math.max(0, Math.min(k, 4 - k, 1)); }; return [f(5), f(3), f(1)].map(x => Math.round(x * 255)); };
    const colors = [];
    for (let h = 0; h < 360; h += 0.5) for (const s of [0.3, 0.49, 0.5, 0.52, 0.8, 1]) for (const v of [0.05, 0.1, 0.11, 0.5, 1]) {
        const rgb = hsv(h, s, v); colors.push([rgb, W.color2position(...rgb)]);
    }
    for (let i = 0; i < 6000; i++) { const rgb = [rnd() * 256 | 0, rnd() * 256 | 0, rnd() * 256 | 0]; colors.push([rgb, W.color2position(...rgb)]); }
    for (const rgb of [[0, 0, 0], [255, 255, 255], [128, 128, 128], [255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]]) colors.push([rgb, W.color2position(...rgb)]);

    const pga = [];
    for (let g = 0.5; g < 1500; g *= 1.037) pga.push([g, W.pgaColor(g)]);
    for (const g of [0, -1, 4, 6, 10, 25, 75, 150, 350, 750, 1000, 1001, NaN]) pga.push([Number.isNaN(g) ? null : g, W.pgaColor(g)]);

    const times = [], good = ['2026/11/07 12:34:56', '2026/1/7  2:03:04', '2025/12/31 23:59:59', '2024/02/29 00:00:00', '2026/11/24 09:00:00'];
    for (const s of good) times.push([s, W.parseFrameTime(s)]);

    const scales = {};
    for (const [k, v] of Object.entries(W.SCALES)) scales[k] = [0, 0.1, 0.25, 0.5, 0.77, 0.999, 1].map(p => [p, v.toValue(p)]);
    gz('kmoni-math.json.gz', { colors, pga, times, scales });
}

// ---------------------------------------------------------------------------------------------------------------
// B. Region shake detector: scenario recorded from the ORIGINAL region-shake.js
// ---------------------------------------------------------------------------------------------------------------
{
    const clock = { wall: 1_800_000_000_000 };
    Date.now = () => clock.wall;                       // the engine reads the wall clock; make it ours
    const RS = require('./region-shake.reference.js');

    const raw = JSON.parse(fs.readFileSync(path.join(ROOT, 'ui', 'stations.json'), 'utf8'));
    const stations = [];
    for (const s of raw) {                             // exactly the filter initKmoniStations() applies
        const lat = s.location?.latitude, lon = s.location?.longitude, px = s.point?.center_point?.x, py = s.point?.center_point?.y;
        if (!lat || !lon || !px || !py || s.is_suspended) continue;
        stations.push({ code: s.code, lat, lon, region: s.region, subRegion: s.sub_region });
    }
    const N = stations.length;
    const km = (aLat, aLon, bLat, bLon) => { const r = Math.PI / 180, dl = (bLat - aLat) * r, dn = (bLon - aLon) * r; const h = Math.sin(dl / 2) ** 2 + Math.cos(aLat * r) * Math.cos(bLat * r) * Math.sin(dn / 2) ** 2; return 2 * 6371 * Math.asin(Math.min(1, Math.sqrt(h))); };

    // an island-like station (fewest neighbours within 60 km) and a stuck sensor far from the action (Kyushu)
    let island = 0, best = 1e9;
    stations.forEach((a, i) => { let n = 0; for (const b of stations) if (a !== b && km(a.lat, a.lon, b.lat, b.lon) < 60) n++; if (n < best) { best = n; island = i; } });
    const stuck = stations.findIndex(s => s.lat > 31 && s.lat < 32 && s.lon > 130 && s.lon < 131);

    const q2 = v => Math.round(v * 100) / 100;
    const base = stations.map(() => q2(-2.2 + rnd() * 0.9));
    base[stuck] = 4.2;
    const ops = [];
    let cur = base.map(() => null);                      // what the detector has been told so far
    const T0 = clock.wall;                               // data time of t = 0
    const quakes = [];
    const addQuake = (lat, lon, M, t0, dur) => quakes.push({ lat, lon, M, t0, dur, per: stations.map(s => { const d = km(lat, lon, s.lat, s.lon); return { peak: 6.2 + (M - 7) * 1.1 - 4.5 * Math.log10((d + 20) / 40) + (rnd() - 0.5) * 0.6, delay: d / 3.5 }; }) });
    const valueAt = (i, t) => {
        let v = base[i];
        for (const q of quakes) {
            const o = q.per[i], dt = t - q.t0 - o.delay;
            if (dt <= 0 || o.peak <= v) continue;
            const env = dt < 4 ? dt / 4 : dt < 4 + q.dur ? 1 : Math.exp(-(dt - 4 - q.dur) / 10);
            v = Math.max(v, base[i] + (o.peak - base[i]) * env);
        }
        return v;
    };
    let noise = base.map(() => 0);
    const frame = (t, opts = {}) => {
        const next = stations.map((s, i) => {
            if (opts.offline && opts.offline.has(i)) return null;
            if (opts.identical) return cur[i];
            if (rnd() < 0.03) noise[i] = q2((rnd() - 0.5) * 0.3);          // sparse, quantised noise like real GIF colours
            let v = valueAt(i, t) + noise[i];
            if (opts.add) v += opts.add;
            if (i === island && opts.spike) v += opts.spike;
            if (i === stuck) v = 4.2;
            return q2(v);
        });
        const set = [];
        next.forEach((v, i) => { if (v !== cur[i]) set.push([i, v]); });
        cur = next;
        return set;
    };
    let fired = false; RS.onChange(() => { fired = true; });
    const expect = () => ({ fired, regions: RS.getRegions(), all: RS.getAllRegions(), cells: RS.getCells(), liveMax: RS.getLiveMax(), status: RS.status() });
    const toUpdates = () => stations.map((s, i) => cur[i] === null ? { code: s.code, isOffline: true } : { code: s.code, shindo: cur[i], isOffline: false });
    const run = (op, fn) => { clock.wall = op.wall; fired = false; fn(); op.expect = expect(); ops.push(op); };
    const ingest = (t, opts = {}, kind = 'ingest', dataOffsetMs = 0) => {
        const now = T0 + t * 1000 + dataOffsetMs, wall = now + 150;
        const set = frame(t, opts);
        run({ op: kind, now, wall, set }, () => RS[kind](toUpdates(), now));
    };
    const sweep = wallMs => run({ op: 'sweep', wall: wallMs }, () => RS.sweep());
    const simple = (op, wall, fn, arg) => run({ op, wall, arg }, fn);

    // ---- registration ----
    run({ op: 'register', wall: T0 - 5000 }, () => { for (const s of stations) RS.registerStation(s); });
    ops[0].stations = stations;

    // ---- stage 1: quiet start (warm-up) ----
    for (let t = 0; t < 25; t++) ingest(t);

    // ---- stage 2: three quakes at once, an island spike, offline stations, a duplicate frame ----
    addQuake(37.5, 137.2, 7.0, 25, 14);       // Noto, M7
    addQuake(32.8, 130.9, 5.4, 30, 5);        // Kumamoto: a second, distant event at the same time
    addQuake(36.9, 138.5, 6.0, 70, 6);        // Niigata: ~100 km from Noto, merges into it
    const off = new Set(); while (off.size < 30) off.add(rnd() * N | 0);
    for (let t = 25; t < 95; t++) {
        ingest(t, { spike: t >= 40 && t < 47 ? 3 : 0, offline: t >= 50 && t < 60 ? off : null });
        if (t === 60) ingest(t, {}, 'ingest', 200);              // 200 ms later: a duplicate, must be ignored
    }

    // ---- stage 3: the feed dies; the sweep has to clear the boxes ----
    sweep(T0 + 94 * 1000 + 5000);
    sweep(T0 + 94 * 1000 + 16000);
    sweep(T0 + 94 * 1000 + 17000);

    // ---- stage 4: feed returns after a long gap, then a strong Hokkaido quake ----
    addQuake(43.0, 144.0, 6.8, 140, 10);
    for (let t = 120; t < 185; t++) ingest(t);

    // ---- stage 5: a decode glitch (everything "rises") -> anomaly; then most stations offline -> offline ----
    for (let t = 185; t < 189; t++) ingest(t, { add: 3.5 });
    for (let t = 189; t < 195; t++) ingest(t);
    const most = new Set(); while (most.size < Math.floor(N * 0.75)) most.add(rnd() * N | 0);
    for (let t = 195; t < 199; t++) ingest(t, { offline: most });
    for (let t = 199; t < 215; t++) ingest(t);

    // ---- stage 6: a frozen feed (every station identical for 17 s) -> stale ----
    for (let t = 215; t < 233; t++) ingest(t, { identical: true });
    for (let t = 233; t < 240; t++) ingest(t);

    // ---- stage 7: enable / disable ----
    simple('setEnabled', T0 + 240 * 1000, () => RS.setEnabled(false), false);
    ingest(241);                                                   // ignored while disabled
    simple('setEnabled', T0 + 242 * 1000, () => RS.setEnabled(true), true);
    cur = cur.map(() => null);
    for (let t = 243; t < 260; t++) ingest(t);

    // ---- stage 8: test mode (synthetic feed owns the detector) ----
    simple('beginTest', T0 + 260 * 1000, () => RS.beginTest());
    addQuake(35.4, 139.4, 5.6, 280, 6);
    for (let t = 261; t < 270; t++) ingest(t, {}, 'ingestTest');
    ingest(270, {}, 'ingest');                                     // a real frame during a test: ignored
    for (let t = 271; t < 300; t++) ingest(t, {}, 'ingestTest');
    simple('endTest', T0 + 300 * 1000, () => RS.endTest());
    for (let t = 301; t < 316; t++) ingest(t);

    // ---- a status check long after the last frame (no-feed) ----
    sweep(T0 + 316 * 1000 + 20000);
    gz('shake-scenario.json.gz', { stations: stations.length, ops, cfg: RS.CFG });

    const maxRegions = Math.max(...ops.map(o => o.expect.regions.length)), maxCells = Math.max(...ops.map(o => o.expect.cells.length));
    const healths = [...new Set(ops.map(o => o.expect.status.health))];
    const withLive = ops.filter(o => o.expect.liveMax).length, changed = ops.filter(o => o.expect.fired).length;
    console.log(`ops=${ops.length} stations=${N} island=${stations[island].code}(${best} neighbours) stuck=${stations[stuck].code}`);
    console.log(`max regions listed=${maxRegions} max cells=${maxCells} frames with liveMax=${withLive} onChange fired=${changed}`);
    console.log('health states seen:', healths.join(', '));
}
