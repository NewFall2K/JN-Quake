//! The K-MONI download loop (port of the worker's `processKmoni`).
//!
//! K-MONI publishes one frame per second. The old loop waited a full second AFTER every cycle (latest.json + image
//! round trips), so it fell steadily behind and skipped frames. This one times the next poll for when the next frame is
//! due, retries quickly until it shows up, and only downloads images for a frame that has not been handled yet.

use crate::kmoni::{
    build_display, build_shindo, frame_time_or_now, read_layer, KmoniUpdate, Layer, LayerRead, ShindoFrame, StationPx,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Where decoded frames go (the Tauri layer implements this by emitting events and feeding the detector).
pub trait FrameSink: Send + Sync + 'static {
    /// The displayed layer, ready for the station dots and the "max" read-out.
    fn display(&self, update: KmoniUpdate);
    /// Real-time shindo of every station, for the shake detector. Sent once per new frame, whichever layer is displayed.
    fn shindo(&self, frame: ShindoFrame);
}

#[derive(Clone, Debug)]
pub struct PollerConfig {
    pub base_url: String,
    pub frame_period: Duration,
    pub early: Duration,
    pub retry: Duration,
    pub slow_retry: Duration,
    pub give_up: Duration,
    pub request_timeout: Duration,
}

impl Default for PollerConfig {
    fn default() -> Self {
        PollerConfig {
            base_url: "http://www.kmoni.bosai.go.jp".into(),
            frame_period: Duration::from_millis(1000),
            early: Duration::from_millis(100),
            retry: Duration::from_millis(250),
            slow_retry: Duration::from_millis(1000),
            give_up: Duration::from_millis(3000),
            request_timeout: Duration::from_secs(5),
        }
    }
}

struct Inner {
    layer: Mutex<Layer>,
    want_shindo: AtomicBool,
    stopped: AtomicBool,
    wake: Notify,
}

/// Cheap, cloneable remote control for a running [`Poller`].
#[derive(Clone)]
pub struct PollerControl(Arc<Inner>);

impl PollerControl {
    pub fn layer(&self) -> Layer {
        *self.0.layer.lock().unwrap()
    }
    /// Switch the displayed layer; redraws right away instead of waiting for the next scheduled poll.
    pub fn set_layer(&self, l: Layer) {
        *self.0.layer.lock().unwrap() = l;
        self.0.wake.notify_one();
    }
    pub fn want_shindo(&self) -> bool {
        self.0.want_shindo.load(Ordering::Relaxed)
    }
    /// Off = no extra jma_s download while another layer is shown (and no frames for the detector).
    pub fn set_shindo_feed(&self, on: bool) {
        self.0.want_shindo.store(on, Ordering::Relaxed);
    }
    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::Relaxed);
        self.0.wake.notify_one();
    }
    fn is_stopped(&self) -> bool {
        self.0.stopped.load(Ordering::Relaxed)
    }
}

pub struct Poller {
    cfg: PollerConfig,
    stations: Vec<StationPx>,
    sink: Arc<dyn FrameSink>,
    ctl: PollerControl,
    client: reqwest::Client,
    last_frame: Option<String>,    // latest_time of the last frame fully handled
    last_display: Option<Layer>,   // layer the display was last updated for
    frame_fail_since: Option<Instant>, // when the current frame first failed to download (images can lag latest.json)
    idle_polls: u32,               // polls in a row that found no new frame
}

impl Poller {
    pub fn new(cfg: PollerConfig, stations: Vec<StationPx>, sink: Arc<dyn FrameSink>) -> (Poller, PollerControl) {
        let ctl = PollerControl(Arc::new(Inner {
            layer: Mutex::new(Layer::AcmapS), // the worker's default; the UI sets the real one right after start
            want_shindo: AtomicBool::new(true),
            stopped: AtomicBool::new(false),
            wake: Notify::new(),
        }));
        let client = reqwest::Client::builder()
            .timeout(cfg.request_timeout)
            .user_agent("JN-Quake")
            .build()
            .expect("HTTP client");
        let p = Poller {
            cfg,
            stations,
            sink,
            ctl: ctl.clone(),
            client,
            last_frame: None,
            last_display: None,
            frame_fail_since: None,
            idle_polls: 0,
        };
        (p, ctl)
    }

    /// Runs until [`PollerControl::stop`] is called.
    pub async fn run(mut self) {
        while !self.ctl.is_stopped() {
            let delay = self.cycle().await;
            if self.ctl.is_stopped() {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = self.ctl.0.wake.notified() => {}
            }
        }
    }

    async fn get(&self, url: &str) -> Result<reqwest::Response, String> {
        let r = self.client.get(url).send().await.map_err(|e| e.to_string())?;
        if !r.status().is_success() {
            return Err(format!("HTTP {}", r.status()));
        }
        Ok(r)
    }

    /// Downloads one layer's GIF for a frame and reads every station's pixel. `None` = not available (yet).
    async fn read_layer(&self, layer: Layer, date: &str, time: &str) -> Option<LayerRead> {
        let url = format!("{}/data/map_img/RealTimeImg/{}/{}/{}.{}.gif", self.cfg.base_url, layer.as_str(), date, time, layer.as_str());
        let bytes = self.get(&url).await.ok()?.bytes().await.ok()?;
        read_layer(&bytes, &self.stations).ok()
    }

    /// One poll. Returns how long to wait before the next one.
    async fn cycle(&mut self) -> Duration {
        if self.stations.is_empty() {
            return Duration::from_secs(1);
        }
        let started = Instant::now();
        // Lock the layer for this whole cycle so image and label can never mismatch
        let layer = self.ctl.layer();
        let send_shindo = self.ctl.want_shindo();
        // after an error: back off
        self.cycle_inner(layer, send_shindo, started).await.unwrap_or(self.cfg.slow_retry)
    }

    async fn cycle_inner(&mut self, layer: Layer, send_shindo: bool, started: Instant) -> Result<Duration, String> {
        let ts = crate::util::now_ms();
        let body = self
            .get(&format!("{}/webservice/server/pros/latest.json?_={}", self.cfg.base_url, ts))
            .await?
            .bytes()
            .await
            .map_err(|e| e.to_string())?;
        let latest: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        let latest_time = latest.get("latest_time").and_then(|v| v.as_str()).ok_or("no latest_time")?.to_string();

        let new_frame = self.last_frame.as_deref() != Some(latest_time.as_str());
        let layer_changed = self.last_display != Some(layer); // same frame, but the user switched layer: redraw it

        if !new_frame && !layer_changed {
            // nothing new yet: poll again soon, but ease off if kmoni has stalled
            self.idle_polls += 1;
            return Ok(if self.idle_polls <= 6 { self.cfg.retry } else { self.cfg.slow_retry });
        }

        let date = latest_time.replace('/', "");
        let date = &date[..date.len().min(8)];
        let time = latest_time.replace(['/', ' ', ':'], "");

        // Displayed layer + (when it is not already shindo) the jma_s frame for region detection, downloaded together
        let want_extra = new_frame && send_shindo && layer != Layer::JmaS;
        let (display, shindo_only) = tokio::join!(self.read_layer(layer, date, &time), async {
            if want_extra {
                self.read_layer(Layer::JmaS, date, &time).await
            } else {
                None
            }
        });

        if let Some(d) = &display {
            // Drop the result if the user switched layer while we were downloading
            if layer == self.ctl.layer() && !self.ctl.is_stopped() {
                self.sink.display(build_display(layer, &self.stations, d));
                self.last_display = Some(layer);
            }
        }

        // Region shake detection feed: independent of the displayed layer, so a layer switch never costs it a frame.
        let shindo_layer = if layer == Layer::JmaS { display.as_ref() } else { shindo_only.as_ref() };
        if new_frame && send_shindo && !self.ctl.is_stopped() {
            if let Some(s) = shindo_layer {
                self.sink.shindo(build_shindo(&self.stations, s, frame_time_or_now(&latest_time)));
            }
        }

        if new_frame {
            if display.is_some() || shindo_layer.is_some() {
                self.last_frame = Some(latest_time);
                self.frame_fail_since = None;
                self.idle_polls = 0;
                // the next frame is due ~1 s after this one appeared: poll just before it
                let spent = started.elapsed();
                Ok(self.cfg.frame_period.saturating_sub(self.cfg.early).saturating_sub(spent).max(Duration::from_millis(50)))
            } else {
                // the image is not up yet (it can trail latest.json): retry quickly, but give up on this frame eventually
                match self.frame_fail_since {
                    None => self.frame_fail_since = Some(Instant::now()),
                    Some(t) if t.elapsed() > self.cfg.give_up => {
                        self.last_frame = Some(latest_time);
                        self.frame_fail_since = None;
                    }
                    _ => {}
                }
                Ok(self.cfg.retry)
            }
        } else {
            Ok(self.cfg.retry)
        }
    }
}
