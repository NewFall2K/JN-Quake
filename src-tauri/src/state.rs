use crate::colors::ColorStore;
use jnq_core::kmoni::{KmoniUpdate, ShindoFrame};
use jnq_core::poller::{FrameSink, PollerControl};
use jnq_core::recorder::Recorder;
use jnq_core::shake::{Config, ShakeEngine};
use jnq_core::util::now_ms;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use tauri::{AppHandle, Emitter};

/// A panic in one command must not wedge the detector for the rest of the session.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct AppState {
    pub engine: Arc<Mutex<ShakeEngine>>,
    pub recorder: Arc<Mutex<Recorder>>,
    pub poller: Mutex<Option<PollerControl>>,
    pub colors: ColorStore,
    pub recordings_dir: PathBuf,
    pub http: reqwest::Client,
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> std::io::Result<Self> {
        Ok(AppState {
            engine: Arc::new(Mutex::new(ShakeEngine::new(Config::default()))),
            recorder: Arc::new(Mutex::new(Recorder::new())),
            poller: Mutex::new(None),
            colors: ColorStore::open(data_dir.join("colors"))?,
            recordings_dir: data_dir.join("recordings"),
            http: crate::http::client(),
        })
    }

    /// Runs in the page before any of its own scripts: hands over the colour files so the UI can read them synchronously.
    pub fn boot_script(&self) -> String {
        let boot = serde_json::json!({
            "colors": self.colors.read_all(),
            "colorsDir": self.colors.dir().to_string_lossy(),
            "version": env!("CARGO_PKG_VERSION"),
        });
        format!("window.__JNQ_BOOT = {};", boot)
    }
}

/// Receives frames from the poller: forwards the displayed layer to the UI, and feeds the shindo frame to the detector
/// and the recorder, then tells the UI what the detector now shows.
pub struct TauriSink {
    pub app: AppHandle,
    pub engine: Arc<Mutex<ShakeEngine>>,
    pub recorder: Arc<Mutex<Recorder>>,
}

impl FrameSink for TauriSink {
    fn display(&self, update: KmoniUpdate) {
        let _ = self.app.emit("kmoni-update", &update);
    }

    fn shindo(&self, frame: ShindoFrame) {
        let snap = lock(&self.engine).ingest(&frame.updates, frame.frame_time, now_ms());
        {
            let mut rec = lock(&self.recorder);
            if !rec.has_codes() {
                let codes = lock(&self.engine).station_codes();
                rec.ensure_codes(|| codes);
            }
            rec.push(&frame.updates, frame.frame_time, snap.regions.iter().map(|r| r.id.clone()).collect(), snap.cells.len());
        }
        let _ = self.app.emit("shake-state", &snap);
    }
}
