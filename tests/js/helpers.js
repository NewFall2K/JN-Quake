// Test helpers: load platform.js / shake-proxy.js into Node with a fake Tauri.
'use strict';
const path = require('path');
const ROOT = path.resolve(__dirname, '..', '..');
const UI = path.join(ROOT, 'ui');

function fresh(file) {
    delete require.cache[require.resolve(file)];
    return require(file);
}

/** A fake `window.__TAURI__`; `handlers` answers invoke() by command name. */
function fakeTauri(handlers = {}) {
    const t = { invokes: [], listeners: {}, win: null, handlers };
    t.win = {
        calls: [],
        minimize() { this.calls.push('minimize'); },
        toggleMaximize() { this.calls.push('toggleMaximize'); },
        close() { this.calls.push('close'); },
        startDragging() { this.calls.push('startDragging'); },
        isMaximized: async () => false,
        onResized: async () => () => {},
    };
    t.api = {
        core: {
            invoke: (cmd, args) => {
                t.invokes.push([cmd, args]);
                const h = t.handlers[cmd];
                try { return Promise.resolve(typeof h === 'function' ? h(args) : h); } catch (e) { return Promise.reject(e); }
            },
        },
        event: { listen: (ev, fn) => { t.listeners[ev] = fn; return Promise.resolve(() => { delete t.listeners[ev]; }); } },
        window: { getCurrentWindow: () => t.win },
    };
    t.emit = (ev, payload) => t.listeners[ev] && t.listeners[ev]({ payload });
    return t;
}

/** Load platform.js against a fake browser + Tauri. Returns { JNQ, t, doc } */
function loadPlatform({ colors = {}, handlers = {}, tauri = true, nativeFetch } = {}) {
    const t = fakeTauri(handlers);
    const doc = { listeners: {} };
    doc.addEventListener = (type, fn) => { (doc.listeners[type] = doc.listeners[type] || []).push(fn); };
    const g = globalThis;
    g.window = g;
    g.document = doc;
    g.location = { origin: 'http://tauri.localhost', href: 'http://tauri.localhost/index.html' };
    g.getComputedStyle = (el) => ({ getPropertyValue: () => el._region || '' });
    g.__JNQ_BOOT = { colors, colorsDir: 'C:\\Users\\x\\AppData\\Roaming\\com.jnquake.app\\colors', version: '0.4.0' };
    g.__TAURI__ = tauri ? t.api : undefined;
    g.fetch = nativeFetch || (async () => 'native');
    delete g.JNQ;
    fresh(path.join(UI, 'src', 'platform.js'));
    return { JNQ: g.JNQ, t, doc };
}

/** Load the original (Electron-era) engine, then the new proxy, each with its own globals. */
function loadOriginalEngine() {
    delete globalThis.RegionShake;
    const api = fresh(path.join(ROOT, 'legacy', 'electron', 'region-shake.js'));
    delete globalThis.RegionShake;
    return api;
}
function loadProxy(fakeJNQ) {
    delete globalThis.RegionShake;
    globalThis.JNQ = fakeJNQ;
    const api = fresh(path.join(UI, 'src', 'shake-proxy.js'));
    return api;
}

/** A fake JNQ for the proxy: records ordered() calls, lets the test play Rust's answers. */
function fakeJNQ(answers = {}) {
    const j = { isTauri: true, calls: [], listeners: {} };
    j.ordered = (cmd, args) => {
        j.calls.push([cmd, args]);
        const a = answers[cmd];
        return Promise.resolve(typeof a === 'function' ? a(args) : a);
    };
    j.listen = (ev, fn) => { j.listeners[ev] = fn; return Promise.resolve(() => {}); };
    j.push = (ev, payload) => j.listeners[ev] && j.listeners[ev](payload);
    return j;
}

module.exports = { ROOT, UI, loadPlatform, loadOriginalEngine, loadProxy, fakeJNQ, fakeTauri };
