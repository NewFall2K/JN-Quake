# JN-Quake - v0.3.6-beta-2
a web to track real-time earthquake detections in Japan.


# REQUIRES TAURI!!!

## how to build?
1. download [rust](https://rustup.rs) including *Desktop development with C++* (Visual Studio Tools)
2. `cargo install tauri-cli --version "^2" --locked`
3.
```
cargo tauri dev        # run
cargo tauri build      # installer: target\release\bundle\nsis\JN-Quake_*_x64-setup.exe
```

## current features
*   interactive map (using leaflet.js)
*   epic UIs
*   live data polling
*   and some others

## built with?
*   **Frontend:** HTML5, CSS3, Vanilla JavaScript
*   **Mapping:** [Leaflet.js](https://leafletjs.com/)
*   **Map Tiles:** Esri World Dark Gray Canvas
*   **API Data:** [Wolfx API](https://wolfx.jp/) (JMA Earthquake Data)

## inspirations
* https://github.com/lukemattle/webquake
* https://github.com/ingen084/KyoshinEewViewerIngen

## credits
* JMA (original information)
* ingen084 [observation point coordinates](https://github.com/ingen084/kyoshin-monitor-observation-points)
* P2PQuake (tsunami / intensity information) (will renew the tsunami UIs later)
* t0729, JQuake (heavily inspired to make this one possible)
* and so many others...


more features soon...
