// K-MONI worker: downloads the realtime GIF, converts pixel colours to real values.
// Colour -> scale position (0..1) uses フランソワ's polynomial interpolation
// (https://qiita.com/NoneType1/items/a4d2cf932e20b56ca444), as used by t0729.

let stationData = [];
let canvas = null;
let ctx = null;
let currentMapType = 'acmap_s';
let running = false;
// Region shake detection needs the jma_s (shindo) layer EVERY second, whatever layer is displayed. When another layer is
// shown the worker downloads the jma_s frame as well and reports it in its own SHINDO_UPDATE message.
let wantShindo = true;

const LATEST_URL = "http://www.kmoni.bosai.go.jp/webservice/server/pros/latest.json";

// Position p (0..1) -> physical value. Single source of truth for all 3 layers.
const SCALES = {
    jma_s:   { label: 'Shindo', unit: '',      toValue: p => 10 * p - 3 },              // -3 .. 7
    acmap_s: { label: 'PGA',    unit: 'gal',   toValue: p => Math.pow(10, 5 * p - 2) }, // 0.01 .. 1000 gal
    vcmap_s: { label: 'PGV',    unit: 'cm/s',  toValue: p => Math.pow(10, 5 * p - 3) }  // 0.001 .. 100 cm/s
};

// ---- Custom PGA colour scale (gal) ----
// Colours are interpolated in log10(gal) between these stops, so it fades smoothly.
// Each band's "pure" colour sits near the middle of its range; the gradient begins at ~4 gal.
const PGA_STOPS = [
    [4,    [255, 255, 255]],  //   0 -   5  white (fade starts at 4)
    [6,    [255, 238,   0]],  //   5 -  10  yellow
    [10,   [255, 226,   0]],
    [25,   [255, 176,   0]],  //  10 -  50  orange-yellow
    [75,   [255, 122,   0]],  //  50 - 100  orange
    [150,  [255,  30,  30]],  // 100 - 200  red
    [350,  [170,   0,   0]],  // 200 - 500  dark red
    [750,  [130,   0,  60]],  // 500 - 1000 darker red / dark pink
    [1000, [100,   0,  70]]
];

function pgaColor(gal) {
    if (!(gal > PGA_STOPS[0][0])) return 'rgb(255, 255, 255)';
    const last = PGA_STOPS[PGA_STOPS.length - 1];
    if (gal >= last[0]) return `rgb(${last[1].join(', ')})`;
    for (let i = 0; i < PGA_STOPS.length - 1; i++) {
        const [g0, c0] = PGA_STOPS[i], [g1, c1] = PGA_STOPS[i + 1];
        if (gal <= g1) {
            const t = (Math.log10(gal) - Math.log10(g0)) / (Math.log10(g1) - Math.log10(g0));
            const c = c0.map((v, k) => Math.round(v + (c1[k] - v) * t));
            return `rgb(${c[0]}, ${c[1]}, ${c[2]})`;
        }
    }
    return 'rgb(255, 255, 255)';
}

// Returns scale position 0..1, or null if the pixel is not a scale colour
// (transparent / grey = offline station).
function color2position(r, g, b) {
    const rF = r / 255, gF = g / 255, bF = b / 255;
    const max = Math.max(rF, gF, bF), min = Math.min(rF, gF, bF);
    const d = max - min;
    const s = max === 0 ? 0 : d / max;
    const v = max;
    let h = 0;

    if (d !== 0) {
        switch (max) {
            case rF: h = (gF - bF) / d + (gF < bF ? 6 : 0); break;
            case gF: h = (bF - rF) / d + 2; break;
            default: h = (rF - gF) / d + 4; break;
        }
        h /= 6;
    }

    // Same gate for "online" and "valid colour" (0.5 tolerates GIF compression;
    // the original Java uses 0.75)
    if (!(v > 0.1 && s > 0.5)) return null;

    let p;
    if (h > 0.1476) {
        p = 280.31 * Math.pow(h, 6) - 916.05 * Math.pow(h, 5) + 1142.6 * Math.pow(h, 4)
          - 709.95 * Math.pow(h, 3) + 234.65 * Math.pow(h, 2) - 40.27 * h + 3.2217;
    } else if (h > 0.001) {
        p = 151.4 * Math.pow(h, 4) - 49.32 * Math.pow(h, 3) + 6.753 * Math.pow(h, 2)
          - 2.481 * h + 0.9033;
    } else {
        p = -0.005171 * Math.pow(v, 2) - 0.3282 * v + 1.2236;
    }
    return Math.max(0, Math.min(1, p));
}

// kmoni's latest_time is JST ("2026/11/07 12:34:56"); the detector counts seconds of data time, not message arrivals
// (this loop takes ~1 s + download time per cycle, so it skips frames now and then).
function parseFrameTime(str) {
    const m = String(str).match(/(\d{4})\/(\d{1,2})\/(\d{1,2})\s+(\d{1,2}):(\d{2}):(\d{2})/);
    return m ? Date.UTC(+m[1], +m[2] - 1, +m[3], +m[4], +m[5], +m[6]) - 9 * 60 * 60 * 1000 : Date.now();
}

// Downloads one layer's GIF for a frame and reads every station's scale position (null = offline) plus its raw colour.
// There is no await between drawing and reading the pixels, so two layers can safely share the one canvas.
async function readLayer(mapType, dateStr, timeStr) {
    const gifUrl = `http://www.kmoni.bosai.go.jp/data/map_img/RealTimeImg/${mapType}/${dateStr}/${timeStr}.${mapType}.gif`;
    const imageResponse = await fetch(gifUrl);
    if (!imageResponse.ok) return null;

    const blob = await imageResponse.blob();
    const bmp = await createImageBitmap(blob);

    if (!canvas || canvas.width !== bmp.width || canvas.height !== bmp.height) {
        canvas = new OffscreenCanvas(bmp.width, bmp.height);
        ctx = canvas.getContext('2d', { willReadFrequently: true });
    }

    ctx.clearRect(0, 0, canvas.width, canvas.height);
    ctx.drawImage(bmp, 0, 0);
    if (bmp.close) bmp.close();
    const imgData = ctx.getImageData(0, 0, canvas.width, canvas.height).data;

    const positions = new Array(stationData.length).fill(null);
    const colors = new Array(stationData.length).fill(null);
    for (let n = 0; n < stationData.length; n++) {
        const station = stationData[n];
        if (station.x >= 0 && station.x < canvas.width && station.y >= 0 && station.y < canvas.height) {
            const i = (station.y * canvas.width + station.x) * 4;
            if (imgData[i + 3] > 0) {
                const p = color2position(imgData[i], imgData[i + 1], imgData[i + 2]);
                if (p !== null) {
                    positions[n] = p;
                    colors[n] = `rgb(${imgData[i]}, ${imgData[i + 1]}, ${imgData[i + 2]})`;
                }
            }
        }
    }
    return { positions, colors };
}

// ---- Frame pacing ----
// kmoni publishes one frame per second. The old loop waited a full second AFTER every cycle (latest.json + image round
// trips), so it fell steadily behind and skipped frames. Now the next poll is timed for when the next frame is due, retries
// quickly until it shows up, and only downloads images for a frame that has not been handled yet.
let lastFrameStr = null;      // latest_time of the last frame fully handled
let lastDisplayType = null;   // layer the display was last updated for
let frameFailSince = 0;       // when the current frame first failed to download (images can lag latest.json a little)
let idlePolls = 0;            // polls in a row that found no new frame
let pollTimer = null, busy = false;
const FRAME_PERIOD_MS = 1000, EARLY_MS = 100, RETRY_MS = 250, SLOW_RETRY_MS = 1000, GIVE_UP_MS = 3000;

async function processKmoni() {
    if (stationData.length === 0) {
        setTimeout(processKmoni, 1000);
        return;
    }

    busy = true;
    const cycleStart = Date.now();
    let nextDelay = SLOW_RETRY_MS;       // after an error: back off

    // Lock the layer for this whole cycle so image and label can never mismatch
    const mapType = currentMapType;
    const scale = SCALES[mapType];
    const sendShindo = wantShindo;

    try {
        const timeResponse = await fetch(`${LATEST_URL}?_=${Date.now()}`);
        if (!timeResponse.ok) throw new Error("Time API failed");

        const timeData = await timeResponse.json();
        const latestTimeStr = timeData.latest_time;

        const newFrame = latestTimeStr !== lastFrameStr;
        const layerChanged = mapType !== lastDisplayType;   // same frame, but the user switched layer: redraw it

        if (!newFrame && !layerChanged) {
            // nothing new yet: poll again soon, but ease off if kmoni has stalled
            idlePolls++;
            nextDelay = idlePolls <= 6 ? RETRY_MS : SLOW_RETRY_MS;
        } else {
            const dateStr = latestTimeStr.replace(/\//g, "").substring(0, 8);
            const timeStr = latestTimeStr.replace(/[\/ :]/g, "");

            // Displayed layer + (when it is not already shindo) the jma_s frame for region detection, downloaded together
            const [display, shindoOnly] = await Promise.all([
                readLayer(mapType, dateStr, timeStr).catch(() => null),
                (newFrame && sendShindo && mapType !== 'jma_s') ? readLayer('jma_s', dateStr, timeStr).catch(() => null) : null
            ]);

            if (display) {
                const updates = [];
                let maxPosition = -1;

                for (let n = 0; n < stationData.length; n++) {
                    const p = display.positions[n];
                    if (p === null) {
                        updates.push({ code: stationData[n].code, isOffline: true });
                        continue;
                    }
                    if (p > maxPosition) maxPosition = p;
                    updates.push({
                        code: stationData[n].code,
                        color: display.colors[n],
                        value: scale.toValue(p),
                        isOffline: false
                    });
                }

                // Drop the result if the user switched layer while we were downloading
                if (mapType === currentMapType) {
                    const hasValidData = maxPosition >= 0;
                    postMessage({
                        type: 'KMONI_UPDATE',
                        updates,
                        hasValidData,
                        maxPosition: hasValidData ? maxPosition : 0,
                        maxValue: hasValidData ? scale.toValue(maxPosition) : null,
                        maxColor: (hasValidData && mapType === 'acmap_s') ? pgaColor(scale.toValue(maxPosition)) : null,
                        label: scale.label,
                        unit: scale.unit,
                        mapType
                    });
                    lastDisplayType = mapType;
                }
            }

            // Region shake detection feed: independent of the displayed layer, so a layer switch never costs it a frame.
            const shindoLayer = mapType === 'jma_s' ? display : shindoOnly;
            if (newFrame && sendShindo && shindoLayer) {
                const jma = SCALES.jma_s;
                postMessage({
                    type: 'SHINDO_UPDATE',
                    frameTime: parseFrameTime(latestTimeStr),
                    updates: stationData.map((st, n) => {
                        const p = shindoLayer.positions[n];
                        return p === null
                            ? { code: st.code, isOffline: true }
                            : { code: st.code, shindo: Math.round(jma.toValue(p) * 100) / 100, isOffline: false };
                    })
                });
            }

            if (newFrame) {
                if (display || shindoLayer) {
                    lastFrameStr = latestTimeStr; frameFailSince = 0; idlePolls = 0;
                    // the next frame is due ~1 s after this one appeared: poll just before it
                    nextDelay = Math.max(50, FRAME_PERIOD_MS - EARLY_MS - (Date.now() - cycleStart));
                } else {
                    // the image is not up yet (it can trail latest.json): retry quickly, but give up on this frame eventually
                    if (!frameFailSince) frameFailSince = Date.now();
                    else if (Date.now() - frameFailSince > GIVE_UP_MS) { lastFrameStr = latestTimeStr; frameFailSince = 0; }
                    nextDelay = RETRY_MS;
                }
            } else {
                nextDelay = RETRY_MS;
            }
        }
    } catch (err) {
        // network hiccup - just retry (nextDelay stays at the slow back-off)
    }

    busy = false;
    pollTimer = setTimeout(processKmoni, nextDelay);
}

self.onmessage = (e) => {
    if (e.data.type === 'INIT_STATIONS') {
        stationData = e.data.stations;
        if (!running) { running = true; processKmoni(); }   // never start two loops
    } else if (e.data.type === 'SET_MAP_TYPE' && SCALES[e.data.mapType]) {
        currentMapType = e.data.mapType;
        // redraw right away instead of waiting for the next scheduled poll (a running cycle picks the change up by itself)
        if (running && !busy) { clearTimeout(pollTimer); processKmoni(); }
    } else if (e.data.type === 'SET_SHINDO_FEED') {
        wantShindo = !!e.data.enabled;      // off = no extra jma_s download while another layer is shown
    }
};