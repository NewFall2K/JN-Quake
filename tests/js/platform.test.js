'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { loadPlatform, fakeJNQ } = require('./helpers');

const b64 = (s) => Buffer.from(s).toString('base64');
const tick = (ms = 5) => new Promise((r) => setTimeout(r, ms));
const quiet = () => { const w = console.warn; console.warn = () => {}; return () => (console.warn = w); };

test('colours facade: synchronous reads, write-through, ordered persistence', async () => {
    const { JNQ, t } = loadPlatform({ colors: { 'colors.json': '{"a":1}', 'B.json': '{"b":2}' } });
    const dir = JNQ.colorsDir, join = JNQ.path.join;
    assert.equal(JNQ.fs.existsSync(dir), true);
    assert.deepEqual(JNQ.fs.readdirSync(dir), ['B.json', 'colors.json']);
    assert.equal(JNQ.fs.readFileSync(join(dir, 'colors.json'), 'utf8'), '{"a":1}');
    assert.throws(() => JNQ.fs.readFileSync(join(dir, 'nope.json')), { code: 'ENOENT' });

    JNQ.fs.writeFileSync(join(dir, 'new.json'), '{"n":1}');
    assert.equal(JNQ.fs.readFileSync(join(dir, 'new.json')), '{"n":1}', 'visible immediately');
    JNQ.fs.renameSync(join(dir, 'new.json'), join(dir, 'renamed.json'));
    JNQ.fs.unlinkSync(join(dir, 'B.json'));
    JNQ.fs.writeFileSync(join(dir, 'notes.txt'), 'x');                    // not .json: memory only
    JNQ.fs.renameSync(join(dir, 'renamed.json'), join(dir, 'renamed.json.old')); // retire: deletes the file on disk
    await tick(20);
    assert.deepEqual(t.invokes, [
        ['colors_write', { name: 'new.json', content: '{"n":1}' }],
        ['colors_rename', { from: 'new.json', to: 'renamed.json' }],
        ['colors_delete', { name: 'B.json' }],
        ['colors_delete', { name: 'renamed.json' }],
    ]);
    assert.deepEqual(JNQ.fs.readdirSync(dir), ['colors.json', 'notes.txt', 'renamed.json.old']);
});

test('colours facade: nothing outside the folder is reachable', () => {
    const { JNQ } = loadPlatform({ colors: { 'colors.json': '{}' } });
    const d = JNQ.colorsDir;
    for (const bad of [d + '/../x.json', d + '/sub/x.json', '/etc/passwd', 'C:\\Windows\\win.ini', '']) {
        assert.equal(JNQ.fs.existsSync(bad), false, bad);
        assert.throws(() => JNQ.fs.readFileSync(bad), { code: 'ENOENT' }, bad);
        assert.throws(() => JNQ.fs.writeFileSync(bad, 'x'), { code: 'ENOENT' }, bad);
    }
    assert.equal(JNQ.fs.existsSync(d + '\\colors.json'), true, 'backslashes are normalised');
});

test('a failing disk write never throws into the UI code', async () => {
    const restore = quiet();
    try {
        const { JNQ, t } = loadPlatform({ handlers: { colors_write: () => { throw new Error('disk full'); }, colors_delete: {} } });
        assert.doesNotThrow(() => JNQ.fs.writeFileSync(JNQ.colorsDir + '/a.json', '{}'));
        JNQ.fs.writeFileSync(JNQ.colorsDir + '/b.json', '{}');
        await tick(20);
        assert.equal(t.invokes.length, 2, 'the chain keeps going after a failure');
    } finally { restore(); }
});

test('without Tauri everything degrades quietly', async () => {
    const { JNQ } = loadPlatform({ tauri: false });
    assert.equal(JNQ.isTauri, false);
    assert.equal(JNQ.fs, null);
    assert.equal(JNQ.colorsDir, null, 'app.js then falls back to localStorage, like before');
    JNQ.window.minimize(); JNQ.window.onMaximizedChange(() => {});
    await assert.rejects(JNQ.invoke('x'), /not running inside Tauri/);
});

test('fetch bridge: cross-origin goes through Rust, same-origin stays native', async () => {
    const { t } = loadPlatform({ handlers: {
        http_fetch: (a) => a.req.url.includes('missing')
            ? { status: 404, statusText: 'Not Found', headers: [['content-type', 'text/plain']], body: b64('nope'), url: a.req.url }
            : a.req.url.includes('empty')
                ? { status: 204, statusText: 'No Content', headers: [], body: '', url: a.req.url }
                : { status: 200, statusText: 'OK', headers: [['content-type', 'application/json']], body: b64('{"x":"日本語"}'), url: a.req.url },
    } });
    assert.equal(await fetch('stations.json'), 'native');
    assert.equal(await fetch('http://tauri.localhost/x.json'), 'native');
    assert.equal(await fetch('data:text/plain,hi'), 'native');
    assert.equal(t.invokes.length, 0);

    const r = await fetch('https://www.jma.go.jp/bosai/quake/data/list.json?_=1', { headers: { Accept: 'application/json' } });
    assert.equal(r.ok, true);
    assert.deepEqual(await r.json(), { x: '日本語' }, 'UTF-8 survives the base64 hop');
    assert.equal(r.headers.get('content-type'), 'application/json');
    assert.deepEqual(t.invokes[0], ['http_fetch', { req: { url: 'https://www.jma.go.jp/bosai/quake/data/list.json?_=1', method: 'GET', headers: [['accept', 'application/json']], body: null } }]);

    const m = await fetch('https://api.wolfx.jp/missing');
    assert.equal(m.ok, false); assert.equal(m.status, 404); assert.equal(await m.text(), 'nope');
    const e = await fetch('https://api.wolfx.jp/empty');
    assert.equal(e.status, 204);
    await fetch('https://api.p2pquake.net/v2/x', { method: 'POST', body: '{"a":1}' });
    assert.equal(t.invokes.at(-1)[1].req.method, 'POST');
    assert.equal(t.invokes.at(-1)[1].req.body, '{"a":1}');
});

test('fetch bridge: network errors look like fetch errors; abort and unsupported bodies are handled', async () => {
    const { t } = loadPlatform({ handlers: { http_fetch: () => { throw new Error('host not allowed: evil.example'); } } });
    await assert.rejects(fetch('https://evil.example/'), (e) => e instanceof TypeError && /Failed to fetch/.test(e.message));
    const ac = new AbortController(); ac.abort();
    await assert.rejects(fetch('https://api.wolfx.jp/x', { signal: ac.signal }), { name: 'AbortError' });
    assert.equal(t.invokes.length, 1, 'an already-aborted request is never sent');
    await assert.rejects(fetch('https://api.wolfx.jp/x', { method: 'POST', body: new Uint8Array(2) }), /only string/);
    // abort while in flight
    const slow = loadPlatform({ handlers: { http_fetch: () => new Promise(() => {}) } });
    const ac2 = new AbortController();
    const p = fetch('https://api.wolfx.jp/slow', { signal: ac2.signal });
    setTimeout(() => ac2.abort(), 5);
    await assert.rejects(p, { name: 'AbortError' });
    void slow;
});

test('KmoniBridge: one start with the settings that arrived with INIT, later changes forwarded in order', async () => {
    const { JNQ, t } = loadPlatform({ handlers: { kmoni_start: undefined, kmoni_set_layer: undefined, kmoni_set_shindo_feed: undefined } });
    const flushed = [];
    globalThis.RegionShake = { _flush: async () => { flushed.push(t.invokes.length); } };
    const bridge = new JNQ.KmoniBridge();
    const got = [];
    bridge.onmessage = (e) => got.push(e.data);

    bridge.postMessage({ type: 'INIT_STATIONS', stations: [{ code: 'A', x: 1, y: 2, lat: 3, lon: 4, extra: 'dropped' }, { code: 'B', x: 5, y: 6 }] });
    bridge.postMessage({ type: 'SET_SHINDO_FEED', enabled: false });
    bridge.postMessage({ type: 'SET_MAP_TYPE', mapType: 'jma_s' });
    assert.equal(t.invokes.length, 0, 'start waits one tick so the following settings are included');
    await tick();
    assert.deepEqual(t.invokes, [['kmoni_start', { stations: [{ code: 'A', x: 1, y: 2 }, { code: 'B', x: 5, y: 6 }], layer: 'jma_s', shindoFeed: false }]]);
    assert.deepEqual(flushed, [0], 'the detector had its stations before the poller started');

    bridge.postMessage({ type: 'SET_MAP_TYPE', mapType: 'vcmap_s' });
    bridge.postMessage({ type: 'SET_SHINDO_FEED', enabled: true });
    await tick();
    assert.deepEqual(t.invokes.slice(1), [['kmoni_set_layer', { layer: 'vcmap_s' }], ['kmoni_set_shindo_feed', { enabled: true }]]);

    t.emit('kmoni-update', { updates: [{ code: 'A', isOffline: true }], hasValidData: false, maxPosition: 0, maxValue: null, maxColor: null, label: 'PGV', unit: 'cm/s', mapType: 'vcmap_s' });
    assert.equal(got.length, 1);
    assert.equal(got[0].type, 'KMONI_UPDATE');
    assert.equal(got[0].mapType, 'vcmap_s');
    bridge.terminate();
    t.emit('kmoni-update', {});
    assert.equal(got.length, 1, 'terminated bridges stay quiet');
    delete globalThis.RegionShake;
});

test('window: controls, maximize reporting and dragging by -webkit-app-region', async () => {
    const { JNQ, t, doc } = loadPlatform();
    JNQ.window.minimize(); JNQ.window.toggleMaximize(); JNQ.window.close();
    assert.deepEqual(t.win.calls, ['minimize', 'toggleMaximize', 'close']);
    const seen = []; JNQ.window.onMaximizedChange((m) => seen.push(m));
    await tick();
    assert.deepEqual(seen, [false]);

    t.win.calls.length = 0;
    const down = (el, o = {}) => doc.listeners.mousedown.forEach((fn) => fn(Object.assign({ target: el, button: 0, detail: 1 }, o)));
    const bar = { nodeType: 1, _region: 'drag', parentElement: null, hasAttribute: () => false };
    const title = { nodeType: 1, _region: '', parentElement: bar, hasAttribute: () => false };       // inherits from the bar
    const btn = { nodeType: 1, _region: 'no-drag', parentElement: bar, hasAttribute: () => false };
    const plain = { nodeType: 1, _region: '', parentElement: null, hasAttribute: () => false };
    const attr = { nodeType: 1, _region: '', parentElement: null, hasAttribute: (a) => a === 'data-jnq-drag' };

    down(title); assert.deepEqual(t.win.calls, ['startDragging']);
    down(btn); down(plain); down(title, { button: 2 }); assert.deepEqual(t.win.calls, ['startDragging'], 'buttons / page / right-click do not drag');
    down(bar, { detail: 2 }); assert.deepEqual(t.win.calls, ['startDragging', 'toggleMaximize'], 'double-click maximizes');
    down(attr); assert.equal(t.win.calls.at(-1), 'startDragging', 'attribute fallback works');
});

test('external links open in the browser; in-app links are left alone', () => {
    const { t, doc } = loadPlatform();
    const click = (href) => {
        let prevented = false, stopped = false;
        const a = { href };
        doc.listeners.click.forEach((fn) => fn({ target: { closest: () => a }, preventDefault: () => (prevented = true), stopImmediatePropagation: () => (stopped = true) }));
        return { prevented, stopped };
    };
    assert.deepEqual(click('https://leafletjs.com/'), { prevented: true, stopped: true });
    assert.deepEqual(t.invokes.at(-1), ['open_url', { url: 'https://leafletjs.com/' }]);
    const n = t.invokes.length;
    assert.deepEqual(click('http://tauri.localhost/#settings'), { prevented: false, stopped: false });
    assert.deepEqual(click('mailto:a@b.c'), { prevented: false, stopped: false });
    assert.equal(t.invokes.length, n);
});
