'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const path = require('path');
const { ROOT, loadOriginalEngine, loadProxy, fakeJNQ } = require('./helpers');

const raw = JSON.parse(fs.readFileSync(path.join(ROOT, 'ui', 'stations.json'), 'utf8'));
const snap = (o) => Object.assign({ seq: 1, changed: false, regions: [], all: [], cells: [], liveMax: null,
    status: { health: 'ok', stations: 3, regions: 1, events: 0, enabled: true, test: false, lastTick: 5 } }, o);

test('the helpers kept in JS are identical to the original engine\'s', () => {
    const orig = loadOriginalEngine();
    const P = loadProxy(fakeJNQ());

    assert.deepEqual(P.CFG, orig.CFG, 'CFG');

    // every (prefecture, sub-area) pair in the real station list
    const pairs = new Set(raw.map((s) => JSON.stringify([s.region, s.sub_region])));
    pairs.add(JSON.stringify([null, null])); pairs.add(JSON.stringify(['-', 'x'])); pairs.add(JSON.stringify(['北海道', '利尻島']));
    for (const p of pairs) {
        const [a, b] = JSON.parse(p);
        assert.equal(P.canonicalRegion(a, b), orig.canonicalRegion(a, b), p);
        const id = orig.canonicalRegion(a, b);
        assert.equal(P.englishName(id), orig.englishName(id), 'englishName ' + id);
    }
    assert.ok(pairs.size > 100, 'covers the real region list');

    const vals = [NaN, Infinity, -Infinity, null, undefined];
    for (let v = -6; v <= 8; v = Math.round((v + 0.01) * 100) / 100) vals.push(v, v + 0.049, v + 0.05, v - 0.001);
    for (const v of vals) {
        assert.equal(P.tierOf(v), orig.tierOf(v), 'tierOf ' + v);
        assert.equal(P.jmaClass(v), orig.jmaClass(v), 'jmaClass ' + v);
        assert.equal(P.levelOf(v), orig.levelOf(v), 'levelOf ' + v);
    }
});

test('stations are registered with Rust as ONE batch, duplicates and bad rows are dropped', async () => {
    const J = fakeJNQ();
    const R = loadProxy(J);
    assert.equal(R.isReady(), false);
    const id = R.registerStation({ code: 'A', lat: 35, lon: 139, region: '山形県', subRegion: '村山' });
    assert.equal(id, '山形県村山');
    R.registerStation({ code: 'B', lat: 36, lon: 140, region: '北海道', subRegion: '利尻島' });
    R.registerStation({ code: 'A', lat: 1, lon: 1, region: 'x', subRegion: 'y' }); // duplicate code
    assert.equal(R.registerStation({ code: 'C', lat: NaN, lon: 1 }), null);          // bad coordinates
    assert.equal(R.registerStation(null), null);
    assert.equal(J.calls.length, 0, 'nothing is sent while the loop is still registering');

    await R._flush();
    assert.equal(J.calls.length, 1);
    assert.equal(J.calls[0][0], 'shake_register');
    assert.deepEqual(J.calls[0][1].stations.map((s) => s.code), ['A', 'B']);
    assert.deepEqual(J.calls[0][1].stations[0], { code: 'A', lat: 35, lon: 139, region: '山形県', subRegion: '村山' });
    assert.equal(R.isReady(), true);
    assert.deepEqual(R.regionIds(), ['山形県村山', '北海道利尻礼文']);
    assert.deepEqual(R.getStations().map((s) => s.region), ['山形県村山', '北海道利尻礼文']);
    await R._flush();
    assert.equal(J.calls.length, 1, 'flushing again sends nothing');
});

test('snapshots from Rust: cached, ordered by seq, listeners only fire on changes', () => {
    const J = fakeJNQ();
    const R = loadProxy(J);
    const fired = [];
    R.onChange((regions, status) => fired.push([regions.map((r) => r.id), status.health]));

    const reg = (id) => ({ id, tier: 2, curTier: 2, held: false, peak: 2.5, cls: '3', nStations: 4, nVotes: 3, level: 2, bounds: [[0, 0], [1, 1]] });
    J.push('shake-state', snap({ seq: 5, changed: false, regions: [reg('東京都')], liveMax: { peak: 2.5, cls: '3', tier: 2, code: 'X', region: '東京都', lat: 1, lon: 2 } }));
    assert.deepEqual(R.getRegions().map((r) => r.id), ['東京都'], 'state is cached even when nothing "changed"');
    assert.equal(R.getLiveMax().code, 'X');
    assert.equal(fired.length, 0, 'no listener call without changed');

    J.push('shake-state', snap({ seq: 6, changed: true, regions: [reg('東京都'), reg('神奈川県')] }));
    assert.equal(fired.length, 1);
    assert.deepEqual(fired[0], [['東京都', '神奈川県'], 'ok']);

    J.push('shake-state', snap({ seq: 6, changed: true, regions: [] }));   // same seq (event + command reply): ignored
    J.push('shake-state', snap({ seq: 3, changed: true, regions: [] }));   // older: ignored
    assert.equal(fired.length, 1);
    assert.equal(R.getRegions().length, 2);

    R.getRegions().pop();                                                  // callers get copies
    assert.equal(R.getRegions().length, 2);
});

test('test mode: flags flip immediately and calls reach Rust in order; real ingest is a no-op', async () => {
    const answers = { shake_begin_test: (a) => snap({ seq: 10, changed: true, status: { health: 'init', stations: 3, regions: 1, events: 0, enabled: true, test: true, lastTick: 0 } }),
                      shake_ingest_test: snap({ seq: 11, changed: true }), shake_end_test: snap({ seq: 12, changed: true }) };
    const J = fakeJNQ(answers);
    const R = loadProxy(J);
    assert.equal(R.ingestTest([{ code: 'A', shindo: 1 }], 1), false, 'ignored outside a test');
    assert.equal(R.ingest([{ code: 'A', shindo: 1 }], 1), false, 'real frames never pass through JS now');
    assert.equal(J.calls.length, 0);

    R.beginTest();
    assert.equal(R.isTest(), true);
    assert.equal(R.status().test, true);
    assert.equal(R.ingestTest([{ code: 'A', shindo: 1.5, isOffline: false }], 1234), true);
    R.endTest();
    assert.equal(R.isTest(), false);
    await new Promise((r) => setTimeout(r, 5));
    assert.deepEqual(J.calls.map((c) => c[0]), ['shake_begin_test', 'shake_ingest_test', 'shake_end_test']);
    assert.deepEqual(J.calls[1][1], { updates: [{ code: 'A', shindo: 1.5, isOffline: false }], now: 1234 });
    R.endTest(); // not in a test: nothing more is sent
    assert.equal(J.calls.length, 3);
});

test('enable / disable is applied locally and forwarded; status() overlays it', async () => {
    const J = fakeJNQ({ shake_set_enabled: (a) => snap({ seq: 2, changed: true, status: { health: 'init', stations: 0, regions: 0, events: 0, enabled: a.on, test: false, lastTick: 0 } }) });
    const R = loadProxy(J);
    assert.equal(R.isEnabled(), true);
    R.setEnabled(false);
    assert.equal(R.isEnabled(), false);
    assert.equal(R.status().enabled, false);
    await new Promise((r) => setTimeout(r, 5));
    assert.deepEqual(J.calls[0], ['shake_set_enabled', { on: false }]);
    R.sweep(); // no-op: Rust sweeps itself
    assert.equal(J.calls.length, 1);
});
