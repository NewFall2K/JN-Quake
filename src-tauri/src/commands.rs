//! Commands the UI can call (`window.__TAURI__.core.invoke`).
//!
//! The `shake_*` ones are deliberately synchronous: Tauri runs sync commands in the order they arrive, which the UI relies
//! on (`begin_test` must be handled before the `ingest_test` that follows it). They only take a few milliseconds.

use crate::http::{self, FetchRequest, FetchResponse};
use crate::state::{lock, AppState, TauriSink};
use jnq_core::kmoni::{Layer, ShindoSample, StationPx};
use jnq_core::poller::{Poller, PollerConfig};
use jnq_core::shake::{Snapshot, StationReg};
use jnq_core::util::now_ms;
use serde::Serialize;
use std::sync::Arc;
use tauri::{AppHandle, State};
use tauri_plugin_opener::OpenerExt;

// ---- region shake detector ----

#[tauri::command]
pub fn shake_register(state: State<'_, AppState>, stations: Vec<StationReg>) -> usize {
    let mut e = lock(&state.engine);
    let wall = now_ms();
    for s in &stations {
        e.register_station(s, wall);
    }
    e.station_count()
}

#[tauri::command]
pub fn shake_set_enabled(state: State<'_, AppState>, on: bool) -> Snapshot {
    lock(&state.engine).set_enabled(on, now_ms())
}

#[tauri::command]
pub fn shake_begin_test(state: State<'_, AppState>) -> Snapshot {
    lock(&state.engine).begin_test(now_ms())
}

#[tauri::command]
pub fn shake_end_test(state: State<'_, AppState>) -> Snapshot {
    lock(&state.engine).end_test(now_ms())
}

#[tauri::command]
pub fn shake_ingest_test(state: State<'_, AppState>, updates: Vec<ShindoSample>, now: Option<i64>) -> Snapshot {
    let wall = now_ms();
    lock(&state.engine).ingest_test(&updates, now.unwrap_or(wall), wall)
}

#[tauri::command]
pub fn shake_snapshot(state: State<'_, AppState>) -> Snapshot {
    lock(&state.engine).snapshot(now_ms())
}

// ---- K-MONI poller ----

/// (Re)starts the 1 Hz K-MONI download loop.
#[tauri::command]
pub fn kmoni_start(app: AppHandle, state: State<'_, AppState>, stations: Vec<StationPx>, layer: String, shindo_feed: bool) -> Result<(), String> {
    let layer = Layer::parse(&layer).ok_or_else(|| format!("unknown layer {layer:?}"))?;
    let sink = Arc::new(TauriSink { app, engine: state.engine.clone(), recorder: state.recorder.clone() });
    let mut cfg = PollerConfig::default();
    // Development / testing: point the poller at a mirror or a mock server instead of www.kmoni.bosai.go.jp
    if let Ok(base) = std::env::var("JNQ_KMONI_BASE") {
        cfg.base_url = base.trim_end_matches('/').to_string();
    }
    let (poller, ctl) = Poller::new(cfg, stations, sink);
    ctl.set_layer(layer);
    ctl.set_shindo_feed(shindo_feed);
    if let Some(old) = lock(&state.poller).replace(ctl) {
        old.stop(); // a page reload starts a new loop; the old one must not keep running
    }
    tauri::async_runtime::spawn(poller.run());
    Ok(())
}

#[tauri::command]
pub fn kmoni_set_layer(state: State<'_, AppState>, layer: String) -> Result<(), String> {
    let layer = Layer::parse(&layer).ok_or_else(|| format!("unknown layer {layer:?}"))?;
    if let Some(p) = lock(&state.poller).as_ref() {
        p.set_layer(layer);
    }
    Ok(())
}

#[tauri::command]
pub fn kmoni_set_shindo_feed(state: State<'_, AppState>, enabled: bool) {
    if let Some(p) = lock(&state.poller).as_ref() {
        p.set_shindo_feed(enabled);
    }
}

// ---- feed recorder ----

#[derive(Serialize)]
pub struct Saved {
    path: String,
    frames: usize,
}

/// Writes the last 20 minutes of the real feed to `<data dir>/recordings/jn-quake-feed-<time>.json.gz`.
#[tauri::command]
pub async fn recorder_save(state: State<'_, AppState>) -> Result<Option<Saved>, String> {
    // copy under the lock (milliseconds), compress and write outside it so the detector never waits for the disk
    let rec = lock(&state.recorder).clone();
    let dir = state.recordings_dir.clone();
    let saved = tauri::async_runtime::spawn_blocking(move || rec.save_gz(&dir, now_ms()))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    Ok(saved.map(|(path, frames)| Saved { path: path.to_string_lossy().into_owned(), frames }))
}

#[tauri::command]
pub fn recorder_count(state: State<'_, AppState>) -> usize {
    lock(&state.recorder).count()
}

// ---- colour settings folder ----

#[tauri::command]
pub fn colors_write(state: State<'_, AppState>, name: String, content: String) -> Result<(), String> {
    state.colors.write(&name, &content)
}

#[tauri::command]
pub fn colors_delete(state: State<'_, AppState>, name: String) -> Result<(), String> {
    state.colors.delete(&name)
}

#[tauri::command]
pub fn colors_rename(state: State<'_, AppState>, from: String, to: String) -> Result<(), String> {
    state.colors.rename(&from, &to)
}

#[tauri::command]
pub fn open_colors_dir(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    app.opener().open_path(state.colors.dir().to_string_lossy(), None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn open_recordings_dir(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    std::fs::create_dir_all(&state.recordings_dir).map_err(|e| e.to_string())?;
    app.opener().open_path(state.recordings_dir.to_string_lossy(), None::<&str>).map_err(|e| e.to_string())
}

// ---- web ----

/// Opens a web link in the user's default browser.
#[tauri::command]
pub fn open_url(app: AppHandle, url: String) -> Result<(), String> {
    if !http::is_openable_url(&url) {
        return Err("only http(s) links can be opened".into());
    }
    app.opener().open_url(url, None::<&str>).map_err(|e| e.to_string())
}

/// `fetch()` for the UI, minus CORS, for the handful of hosts the app talks to (see `http.rs`).
#[tauri::command]
pub async fn http_fetch(state: State<'_, AppState>, req: FetchRequest) -> Result<FetchResponse, String> {
    http::fetch(&state.http, req).await
}
