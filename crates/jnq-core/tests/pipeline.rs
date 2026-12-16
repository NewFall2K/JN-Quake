//! GIF decoding and the poller, against synthetic images and a local mock of the K-MONI server.

use jnq_core::kmoni::{self, color_to_position, read_layer, KmoniUpdate, Layer, ShindoFrame, StationPx};
use jnq_core::poller::{FrameSink, Poller, PollerConfig};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const W: u16 = 352;
const H: u16 = 400;

/// Frame `n`'s colour for station `i`: always a valid scale colour (full saturation, full value).
fn colour(i: usize, n: u32) -> [u8; 3] {
    [255, ((i as u32 * 7 + n * 13) % 200) as u8, 0]
}

fn stations(count: usize) -> Vec<StationPx> {
    (0..count).map(|i| StationPx { code: format!("ST{i:03}"), x: 10 + (i as i32 % 40) * 8, y: 10 + (i as i32 / 40) * 8 }).collect()
}

/// An indexed GIF like K-MONI's: transparent background, one coloured pixel per station.
fn make_gif(px: &[(i32, i32, [u8; 3])]) -> Vec<u8> {
    let mut palette = vec![0u8, 0, 0]; // index 0 = transparent
    let mut idx = vec![0u8; W as usize * H as usize];
    for (n, (x, y, c)) in px.iter().enumerate() {
        palette.extend_from_slice(c);
        idx[*y as usize * W as usize + *x as usize] = (n + 1) as u8;
    }
    let mut out = Vec::new();
    {
        let mut enc = gif::Encoder::new(&mut out, W, H, &palette).unwrap();
        let mut f = gif::Frame::default();
        f.width = W;
        f.height = H;
        f.transparent = Some(0);
        f.buffer = Cow::Owned(idx);
        enc.write_frame(&f).unwrap();
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------

#[test]
fn reads_station_pixels_from_a_gif() {
    let st = stations(100);
    let mut px: Vec<(i32, i32, [u8; 3])> = st.iter().enumerate().map(|(i, s)| (s.x, s.y, colour(i, 0))).collect();
    px[3].2 = [128, 128, 128]; // opaque grey: an offline station
    px[4].2 = [10, 10, 10]; // too dark
    px.truncate(90); // stations 90..99 have no pixel at all (transparent): offline
    let gif = make_gif(&px);

    let mut st = st;
    st.push(StationPx { code: "OUT".into(), x: 9999, y: 5 }); // outside the image
    st.push(StationPx { code: "NEG".into(), x: -1, y: 5 });

    let r = read_layer(&gif, &st).unwrap();
    for i in 0..90 {
        let want = if i == 3 || i == 4 { None } else { color_to_position(255, colour(i, 0)[1], 0) };
        assert_eq!(r.positions[i], want, "station {i}");
        if want.is_some() {
            assert_eq!(r.colors[i], Some(colour(i, 0)), "station {i} colour survives the GIF round trip");
        }
    }
    for i in 90..st.len() {
        assert_eq!(r.positions[i], None, "station {i} has no pixel / is out of bounds");
    }

    // the UI message built from it
    let u = kmoni::build_display(Layer::JmaS, &st, &r);
    assert!(u.has_valid_data && u.max_value.is_some() && u.max_color.is_none());
    assert!(u.updates[3].is_offline && u.updates[3].color.is_none() && u.updates[3].value.is_none());
    let json = serde_json::to_value(&u).unwrap();
    assert_eq!(json["mapType"], "jma_s");
    assert_eq!(json["updates"][3], serde_json::json!({ "code": "ST003", "isOffline": true }));
    assert!(json["updates"][0]["color"].as_str().unwrap().starts_with("rgb(255, "));
    let u2 = kmoni::build_display(Layer::AcmapS, &st, &r);
    assert!(u2.max_color.as_deref().unwrap().starts_with("rgb("), "PGA layer carries the colour for the max read-out");

    assert!(read_layer(b"not a gif", &st).is_err());
}

#[test]
fn an_all_offline_frame_has_no_valid_data() {
    let st = stations(5);
    let r = read_layer(&make_gif(&[]), &st).unwrap();
    let u = kmoni::build_display(Layer::JmaS, &st, &r);
    assert!(!u.has_valid_data);
    let json = serde_json::to_value(&u).unwrap();
    assert!(json["maxValue"].is_null() && json["maxColor"].is_null());
    assert_eq!(json["maxPosition"], 0.0);
}

// ---------------------------------------------------------------------------------------------------------------
// Mock K-MONI server
// ---------------------------------------------------------------------------------------------------------------

#[derive(Default)]
struct Mock {
    frame: u32,
    auto_advance: bool,
    gif_404_remaining: u32,           // images lag behind latest.json: the first N image requests fail
    hits: HashMap<String, u32>,       // "latest" | layer name -> requests
}

async fn serve(state: Arc<Mutex<Mock>>, stations: Vec<StationPx>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (state, stations) = (state.clone(), stations.clone());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                let (status, ctype, body): (&str, &str, Vec<u8>) = {
                    let mut m = state.lock().unwrap();
                    if path.starts_with("/webservice/server/pros/latest.json") {
                        *m.hits.entry("latest".into()).or_default() += 1;
                        let body = format!(r#"{{"latest_time":"2026/11/24 12:00:{:02}"}}"#, m.frame % 60);
                        ("200 OK", "application/json", body.into_bytes())
                    } else if path.starts_with("/data/map_img/RealTimeImg/") {
                        let parts: Vec<&str> = path.split('/').collect(); // "", data, map_img, RealTimeImg, layer, date, file
                        let layer = parts[4].to_string();
                        *m.hits.entry(layer.clone()).or_default() += 1;
                        // the file name must agree with the frame time the poller read from latest.json
                        let want = format!("202611241200{:02}.{layer}.gif", m.frame % 60);
                        if m.gif_404_remaining > 0 {
                            m.gif_404_remaining -= 1;
                            ("404 Not Found", "text/plain", b"not yet".to_vec())
                        } else if parts[5] != "20261124" || parts[6] != want {
                            ("404 Not Found", "text/plain", format!("bad path {path}, want {want}").into_bytes())
                        } else {
                            let f = m.frame;
                            let px: Vec<_> = stations.iter().enumerate().map(|(i, s)| (s.x, s.y, colour(i, f))).collect();
                            ("200 OK", "image/gif", make_gif(&px))
                        }
                    } else {
                        ("404 Not Found", "text/plain", Vec::new())
                    }
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    base
}

#[derive(Default)]
struct Collect {
    display: Mutex<Vec<(Instant, KmoniUpdate)>>,
    shindo: Mutex<Vec<(Instant, ShindoFrame)>>,
}
impl FrameSink for Collect {
    fn display(&self, u: KmoniUpdate) {
        self.display.lock().unwrap().push((Instant::now(), u));
    }
    fn shindo(&self, f: ShindoFrame) {
        self.shindo.lock().unwrap().push((Instant::now(), f));
    }
}

fn fast() -> PollerConfig {
    PollerConfig {
        frame_period: Duration::from_millis(120),
        early: Duration::from_millis(10),
        retry: Duration::from_millis(20),
        slow_retry: Duration::from_millis(60),
        give_up: Duration::from_millis(300),
        request_timeout: Duration::from_secs(2),
        ..PollerConfig::default()
    }
}

fn clock(state: &Arc<Mutex<Mock>>, period_ms: u64) {
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(period_ms)).await;
            let mut m = state.lock().unwrap();
            if m.auto_advance {
                m.frame += 1;
            }
        }
    });
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < Duration::from_secs(6), "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn polls_frames_once_each_and_feeds_the_detector_whichever_layer_is_shown() {
    let st = stations(60);
    let state = Arc::new(Mutex::new(Mock { frame: 1, auto_advance: true, ..Default::default() }));
    clock(&state, 300);
    let base = serve(state.clone(), st.clone()).await;
    let sink = Arc::new(Collect::default());
    let cfg = PollerConfig { base_url: base, frame_period: Duration::from_millis(300), early: Duration::from_millis(30), ..fast() };
    let (poller, ctl) = Poller::new(cfg, st.clone(), sink.clone());
    ctl.set_layer(Layer::AcmapS);
    let task = tokio::spawn(poller.run());

    wait_for("6 shindo frames", || sink.shindo.lock().unwrap().len() >= 6).await;
    ctl.stop();
    task.await.unwrap();

    let shindo = sink.shindo.lock().unwrap();
    let times: Vec<i64> = shindo.iter().map(|(_, f)| f.frame_time).collect();
    // Never a duplicate, never out of order. (On a starved machine a frame can be skipped - the original did too -
    // so consecutiveness is only required for most frames.)
    for w in times.windows(2) {
        assert!(w[1] > w[0] && (w[1] - w[0]) % 1000 == 0, "each K-MONI frame is delivered at most once, in order: {times:?}");
    }
    let consecutive = times.windows(2).filter(|w| w[1] - w[0] == 1000).count();
    assert!(consecutive * 2 >= times.len() - 1, "most frames should be consecutive: {times:?}");
    // 12:00:01 JST == 03:00:01 UTC
    assert_eq!(times[0], jnq_core::util::utc_ms(2026, 11, 24, 3, 0, 1));
    assert_eq!(shindo[0].1.updates.len(), 60);
    assert!(shindo[0].1.updates.iter().all(|u| !u.is_offline && u.shindo.is_some()));

    let display = sink.display.lock().unwrap();
    assert!(display.len() >= 6, "the displayed layer updates every frame");
    assert!(display.iter().all(|(_, u)| u.map_type == Layer::AcmapS && u.label == "PGA" && u.unit == "gal"));
    // the extra jma_s image is downloaded alongside the displayed one
    let m = state.lock().unwrap();
    assert!(m.hits["jma_s"] >= 6 && m.hits["acmap_s"] >= 6, "hits: {:?}", m.hits);
    // and it does not hammer latest.json: ~1 poll per frame plus a few early retries
    assert!(m.hits["latest"] < 6 * 8, "latest.json polled {} times", m.hits["latest"]);
}

#[tokio::test]
async fn switching_layer_redraws_immediately_and_the_shindo_feed_can_be_turned_off() {
    let st = stations(30);
    let state = Arc::new(Mutex::new(Mock { frame: 5, auto_advance: false, ..Default::default() }));
    let base = serve(state.clone(), st.clone()).await;
    let sink = Arc::new(Collect::default());
    let cfg = PollerConfig { base_url: base, frame_period: Duration::from_millis(1500), slow_retry: Duration::from_millis(1500), retry: Duration::from_millis(1500), ..fast() };
    let (poller, ctl) = Poller::new(cfg, st, sink.clone());
    ctl.set_layer(Layer::AcmapS);
    let task = tokio::spawn(poller.run());

    wait_for("first display", || !sink.display.lock().unwrap().is_empty()).await;
    assert_eq!(sink.shindo.lock().unwrap().len(), 1);

    // same frame, other layer: must redraw without waiting for a new frame, and must not re-send the shindo frame
    let t = Instant::now();
    ctl.set_layer(Layer::VcmapS);
    wait_for("redraw as PGV", || sink.display.lock().unwrap().iter().any(|(_, u)| u.map_type == Layer::VcmapS)).await;
    assert!(t.elapsed() < Duration::from_millis(1000), "layer switch took {:?} (the schedule is 1.5 s)", t.elapsed());
    assert_eq!(sink.shindo.lock().unwrap().len(), 1, "same frame: no second shindo frame");

    // shindo feed off, then a new frame: the displayed layer updates but jma_s is no longer downloaded
    ctl.set_shindo_feed(false);
    let jma_before = *state.lock().unwrap().hits.get("jma_s").unwrap_or(&0);
    state.lock().unwrap().frame += 1;
    wait_for("display of the new frame", || sink.display.lock().unwrap().len() >= 3).await;
    assert_eq!(sink.shindo.lock().unwrap().len(), 1, "feed is off");
    assert_eq!(*state.lock().unwrap().hits.get("jma_s").unwrap_or(&0), jma_before, "no extra jma_s download while the feed is off");

    // showing shindo itself needs no extra download: the displayed frame IS the detector frame
    ctl.set_shindo_feed(true);
    state.lock().unwrap().frame += 1;
    ctl.set_layer(Layer::JmaS);
    wait_for("shindo frame while showing jma_s", || sink.shindo.lock().unwrap().len() >= 2).await;
    ctl.stop();
    task.await.unwrap();
}

#[tokio::test]
async fn retries_while_the_image_lags_behind_latest_json() {
    let st = stations(20);
    let state = Arc::new(Mutex::new(Mock { frame: 9, auto_advance: false, gif_404_remaining: 4, ..Default::default() }));
    let base = serve(state.clone(), st.clone()).await;
    let sink = Arc::new(Collect::default());
    let (poller, ctl) = Poller::new(PollerConfig { base_url: base, ..fast() }, st, sink.clone());
    ctl.set_layer(Layer::JmaS);
    let task = tokio::spawn(poller.run());
    wait_for("display after the images appear", || !sink.display.lock().unwrap().is_empty()).await;
    assert_eq!(sink.shindo.lock().unwrap().len(), 1);
    ctl.stop();
    task.await.unwrap();
}

#[tokio::test]
async fn survives_an_unreachable_server_and_stops_on_request() {
    let st = stations(5);
    let sink = Arc::new(Collect::default());
    // nothing listens on this port
    let (poller, ctl) = Poller::new(PollerConfig { base_url: "http://127.0.0.1:9".into(), ..fast() }, st, sink.clone());
    let task = tokio::spawn(poller.run());
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(sink.display.lock().unwrap().is_empty());
    ctl.stop();
    tokio::time::timeout(Duration::from_secs(3), task).await.expect("stops promptly").unwrap();
}
