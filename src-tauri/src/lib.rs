//! JN-Quake desktop shell (Tauri).
//!
//! Rust owns the data path: it downloads K-MONI every second, decodes it, runs the region shake detector and the feed
//! recorder, and pushes the results to the web UI as events. The UI (Leaflet map, panels, EEW rendering) is unchanged
//! HTML/JS in `ui/`; `ui/src/platform.js` is the only file that knows it is running inside Tauri.

mod colors;
mod commands;
mod http;
mod state;

use state::{lock, AppState};
use std::time::Duration;
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            commands::shake_register,
            commands::shake_set_enabled,
            commands::shake_begin_test,
            commands::shake_end_test,
            commands::shake_ingest_test,
            commands::shake_snapshot,
            commands::kmoni_start,
            commands::kmoni_set_layer,
            commands::kmoni_set_shindo_feed,
            commands::recorder_save,
            commands::recorder_count,
            commands::colors_write,
            commands::colors_delete,
            commands::colors_rename,
            commands::open_colors_dir,
            commands::open_recordings_dir,
            commands::open_url,
            commands::http_fetch,
        ])
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            let state = AppState::new(data_dir)?;
            let boot = state.boot_script();
            app.manage(state);

            // Once a second: let boxes run out if the feed dies, and report a feed-health change (e.g. "no-feed").
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut last_health = String::new();
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let st = handle.state::<AppState>();
                    let snap = lock(&st.engine).sweep(jnq_core::util::now_ms());
                    if snap.changed || snap.status.health != last_health {
                        last_health = snap.status.health.clone();
                        let _ = handle.emit("shake-state", &snap);
                    }
                }
            });

            // Frameless + transparent, like the Electron window: the page draws its own title bar and rounded frame.
            // (The window is created here rather than in tauri.conf.json so the boot script can be attached to it.)
            let window = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title("JN-Quake")
                .inner_size(1200.0, 800.0)
                .decorations(false)
                .transparent(true)
                .shadow(false)
                .initialization_script(&boot);
            // WebView2 switches. Passing our own list REPLACES wry's defaults, so they are repeated here.
            //  * autoplay: an EEW alert must be audible without the user having clicked anything first (Electron allowed it)
            //  * no background throttling: the UI keeps ticking (clocks, reconnect watchdogs) while minimized or covered
            #[cfg(windows)]
            let window = window.additional_browser_args(
                "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection \
                 --autoplay-policy=no-user-gesture-required \
                 --disable-background-timer-throttling --disable-renderer-backgrounding --disable-backgrounding-occluded-windows",
            );
            window.build()?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running JN-Quake");
}
