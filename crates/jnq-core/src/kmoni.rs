//! K-MONI real-time image decoding.
//!
//! Port of `kmoni-worker.js` (colour -> value math and GIF sampling). K-MONI publishes one GIF per second per layer;
//! every observation station sits at a fixed pixel, and the pixel colour encodes the reading. The colour -> scale
//! position conversion uses フランソワ's polynomial interpolation
//! (<https://qiita.com/NoneType1/items/a4d2cf932e20b56ca444>), as used by t0729.

use crate::util::{js_round, now_ms, utc_ms};
use serde::{Deserialize, Serialize};

/// The three K-MONI layers the app can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Layer {
    #[serde(rename = "jma_s")]
    JmaS,
    #[serde(rename = "acmap_s")]
    AcmapS,
    #[serde(rename = "vcmap_s")]
    VcmapS,
}

impl Layer {
    pub fn as_str(self) -> &'static str {
        match self {
            Layer::JmaS => "jma_s",
            Layer::AcmapS => "acmap_s",
            Layer::VcmapS => "vcmap_s",
        }
    }
    pub fn parse(s: &str) -> Option<Layer> {
        match s {
            "jma_s" => Some(Layer::JmaS),
            "acmap_s" => Some(Layer::AcmapS),
            "vcmap_s" => Some(Layer::VcmapS),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Layer::JmaS => "Shindo",
            Layer::AcmapS => "PGA",
            Layer::VcmapS => "PGV",
        }
    }
    pub fn unit(self) -> &'static str {
        match self {
            Layer::JmaS => "",
            Layer::AcmapS => "gal",
            Layer::VcmapS => "cm/s",
        }
    }
    /// Scale position `p` (0..1) -> physical value. Single source of truth for all 3 layers.
    pub fn to_value(self, p: f64) -> f64 {
        match self {
            Layer::JmaS => 10.0 * p - 3.0,                  // -3 .. 7
            Layer::AcmapS => 10f64.powf(5.0 * p - 2.0),     // 0.01 .. 1000 gal
            Layer::VcmapS => 10f64.powf(5.0 * p - 3.0),     // 0.001 .. 100 cm/s
        }
    }
}

// ---- Custom PGA colour scale (gal) ----
// Colours are interpolated in log10(gal) between these stops, so it fades smoothly.
const PGA_STOPS: [(f64, [f64; 3]); 9] = [
    (4.0, [255.0, 255.0, 255.0]),
    (6.0, [255.0, 238.0, 0.0]),
    (10.0, [255.0, 226.0, 0.0]),
    (25.0, [255.0, 176.0, 0.0]),
    (75.0, [255.0, 122.0, 0.0]),
    (150.0, [255.0, 30.0, 30.0]),
    (350.0, [170.0, 0.0, 0.0]),
    (750.0, [130.0, 0.0, 60.0]),
    (1000.0, [100.0, 0.0, 70.0]),
];

/// Colour for the "max PGA" read-out.
pub fn pga_color(gal: f64) -> String {
    const WHITE: &str = "rgb(255, 255, 255)";
    if !(gal > PGA_STOPS[0].0) {
        return WHITE.to_string();
    }
    let last = PGA_STOPS[PGA_STOPS.len() - 1];
    if gal >= last.0 {
        return format!("rgb({}, {}, {})", last.1[0], last.1[1], last.1[2]);
    }
    for i in 0..PGA_STOPS.len() - 1 {
        let (g0, c0) = PGA_STOPS[i];
        let (g1, c1) = PGA_STOPS[i + 1];
        if gal <= g1 {
            let t = (gal.log10() - g0.log10()) / (g1.log10() - g0.log10());
            let c: Vec<f64> = (0..3).map(|k| js_round(c0[k] + (c1[k] - c0[k]) * t)).collect();
            return format!("rgb({}, {}, {})", c[0], c[1], c[2]);
        }
    }
    WHITE.to_string()
}

/// Pixel colour -> scale position 0..1, or `None` if the pixel is not a scale colour (grey = offline station).
pub fn color_to_position(r: u8, g: u8, b: u8) -> Option<f64> {
    let (rf, gf, bf) = (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let d = max - min;
    let s = if max == 0.0 { 0.0 } else { d / max };
    let v = max;
    let mut h = 0.0;

    if d != 0.0 {
        h = if max == rf {
            (gf - bf) / d + if gf < bf { 6.0 } else { 0.0 }
        } else if max == gf {
            (bf - rf) / d + 2.0
        } else {
            (rf - gf) / d + 4.0
        };
        h /= 6.0;
    }

    // Same gate for "online" and "valid colour" (0.5 tolerates GIF compression; the original Java uses 0.75)
    if !(v > 0.1 && s > 0.5) {
        return None;
    }

    let p = if h > 0.1476 {
        280.31 * h.powf(6.0) - 916.05 * h.powf(5.0) + 1142.6 * h.powf(4.0) - 709.95 * h.powf(3.0)
            + 234.65 * h.powf(2.0)
            - 40.27 * h
            + 3.2217
    } else if h > 0.001 {
        151.4 * h.powf(4.0) - 49.32 * h.powf(3.0) + 6.753 * h.powf(2.0) - 2.481 * h + 0.9033
    } else {
        -0.005171 * v.powf(2.0) - 0.3282 * v + 1.2236
    };
    Some(p.clamp(0.0, 1.0))
}

/// K-MONI's `latest_time` is JST (`"2026/11/07 12:34:56"`). Returns the UTC instant in ms, or `None` if it does not parse.
/// The detector counts seconds of *data* time, not message arrivals.
pub fn parse_frame_time(s: &str) -> Option<i64> {
    // (\d{4})/(\d{1,2})/(\d{1,2})\s+(\d{1,2}):(\d{2}):(\d{2}), found anywhere in the string
    let b = s.as_bytes();
    let digits = |i: usize, min: usize, max: usize| -> Option<(i64, usize)> {
        let mut j = i;
        while j < b.len() && j - i < max && b[j].is_ascii_digit() {
            j += 1;
        }
        if j - i < min {
            return None;
        }
        Some((s[i..j].parse().ok()?, j))
    };
    let lit = |i: usize, c: u8| if b.get(i) == Some(&c) { Some(i + 1) } else { None };
    'outer: for start in 0..b.len() {
        let attempt = || -> Option<[i64; 6]> {
            let (y, i) = digits(start, 4, 4)?;
            let i = lit(i, b'/')?;
            let (mo, i) = digits(i, 1, 2)?;
            let i = lit(i, b'/')?;
            let (d, mut i) = digits(i, 1, 2)?;
            let ws = i;
            while i < b.len() && (b[i] as char).is_whitespace() {
                i += 1;
            }
            if i == ws {
                return None;
            }
            let (h, i) = digits(i, 1, 2)?;
            let i = lit(i, b':')?;
            let (mi, i) = digits(i, 2, 2)?;
            let i = lit(i, b':')?;
            let (sec, _) = digits(i, 2, 2)?;
            Some([y, mo, d, h, mi, sec])
        };
        if let Some([y, mo, d, h, mi, sec]) = attempt() {
            return Some(utc_ms(y, mo, d, h, mi, sec) - 9 * 60 * 60 * 1000);
        }
        continue 'outer;
    }
    None
}

/// `parse_frame_time`, falling back to "now" like the original (`Date.now()`).
pub fn frame_time_or_now(s: &str) -> i64 {
    parse_frame_time(s).unwrap_or_else(now_ms)
}

// ---------------------------------------------------------------------------------------------------------------
// Station pixels and GIF sampling
// ---------------------------------------------------------------------------------------------------------------

/// A station as the poller needs it: where its pixel is in the K-MONI image.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StationPx {
    pub code: String,
    pub x: i32,
    pub y: i32,
}

/// What one layer's frame says about every station: scale position and raw pixel colour (`None` = offline).
#[derive(Clone, Debug, PartialEq)]
pub struct LayerRead {
    pub positions: Vec<Option<f64>>,
    pub colors: Vec<Option<[u8; 3]>>,
}

#[derive(Debug, thiserror::Error)]
pub enum KmoniError {
    #[error("could not decode the GIF: {0}")]
    Decode(String),
}

/// Decode one K-MONI GIF and read every station's pixel.
pub fn read_layer(gif: &[u8], stations: &[StationPx]) -> Result<LayerRead, KmoniError> {
    let img = image::load_from_memory_with_format(gif, image::ImageFormat::Gif)
        .map_err(|e| KmoniError::Decode(e.to_string()))?
        .to_rgba8();
    Ok(sample(&img, stations))
}

/// Sample station pixels from an already decoded RGBA image.
pub fn sample(img: &image::RgbaImage, stations: &[StationPx]) -> LayerRead {
    let (w, h) = (img.width() as i64, img.height() as i64);
    let mut positions = vec![None; stations.len()];
    let mut colors = vec![None; stations.len()];
    for (n, st) in stations.iter().enumerate() {
        let (x, y) = (st.x as i64, st.y as i64);
        if x >= 0 && x < w && y >= 0 && y < h {
            let px = img.get_pixel(x as u32, y as u32).0;
            if px[3] > 0 {
                if let Some(p) = color_to_position(px[0], px[1], px[2]) {
                    positions[n] = Some(p);
                    colors[n] = Some([px[0], px[1], px[2]]);
                }
            }
        }
    }
    LayerRead { positions, colors }
}

// ---------------------------------------------------------------------------------------------------------------
// Messages for the UI
// ---------------------------------------------------------------------------------------------------------------

/// One station in the displayed layer (the old worker's `KMONI_UPDATE.updates[i]`).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StationUpdate {
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    pub is_offline: bool,
}

/// The old worker's `KMONI_UPDATE` message (minus its `type` tag).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KmoniUpdate {
    pub updates: Vec<StationUpdate>,
    pub has_valid_data: bool,
    pub max_position: f64,
    pub max_value: Option<f64>,
    pub max_color: Option<String>,
    pub label: &'static str,
    pub unit: &'static str,
    pub map_type: Layer,
}

pub fn build_display(layer: Layer, stations: &[StationPx], read: &LayerRead) -> KmoniUpdate {
    let mut updates = Vec::with_capacity(stations.len());
    let mut max_position = -1.0f64;
    for (n, st) in stations.iter().enumerate() {
        match read.positions[n] {
            None => updates.push(StationUpdate { code: st.code.clone(), color: None, value: None, is_offline: true }),
            Some(p) => {
                if p > max_position {
                    max_position = p;
                }
                let c = read.colors[n].unwrap_or([0, 0, 0]);
                updates.push(StationUpdate {
                    code: st.code.clone(),
                    color: Some(format!("rgb({}, {}, {})", c[0], c[1], c[2])),
                    value: Some(layer.to_value(p)),
                    is_offline: false,
                });
            }
        }
    }
    let has_valid_data = max_position >= 0.0;
    KmoniUpdate {
        updates,
        has_valid_data,
        max_position: if has_valid_data { max_position } else { 0.0 },
        max_value: has_valid_data.then(|| layer.to_value(max_position)),
        max_color: (has_valid_data && layer == Layer::AcmapS).then(|| pga_color(layer.to_value(max_position))),
        label: layer.label(),
        unit: layer.unit(),
        map_type: layer,
    }
}

/// One station of the shindo layer, as fed to the shake detector (the old worker's `SHINDO_UPDATE.updates[i]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShindoSample {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shindo: Option<f64>,
    #[serde(default)]
    pub is_offline: bool,
}

/// One K-MONI frame of real-time shindo for every station.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShindoFrame {
    pub frame_time: i64,
    pub updates: Vec<ShindoSample>,
}

pub fn build_shindo(stations: &[StationPx], read: &LayerRead, frame_time: i64) -> ShindoFrame {
    let updates = stations
        .iter()
        .enumerate()
        .map(|(n, st)| match read.positions[n] {
            None => ShindoSample { code: st.code.clone(), shindo: None, is_offline: true },
            Some(p) => ShindoSample {
                code: st.code.clone(),
                shindo: Some(js_round(Layer::JmaS.to_value(p) * 100.0) / 100.0),
                is_offline: false,
            },
        })
        .collect();
    ShindoFrame { frame_time, updates }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_time_is_jst() {
        // 2026/11/07 12:34:56 JST == 03:34:56 UTC
        assert_eq!(parse_frame_time("2026/11/07 12:34:56"), Some(utc_ms(2026, 11, 7, 3, 34, 56)));
        assert_eq!(parse_frame_time("2026/1/7  2:03:04"), Some(utc_ms(2026, 1, 6, 17, 3, 4)));
        assert_eq!(parse_frame_time("garbage"), None);
        assert_eq!(parse_frame_time(""), None);
        // found anywhere, like the regexp
        assert_eq!(parse_frame_time("x 2026/11/07 12:34:56 y"), parse_frame_time("2026/11/07 12:34:56"));
    }

    #[test]
    fn grey_and_dark_pixels_are_offline() {
        assert_eq!(color_to_position(128, 128, 128), None);
        assert_eq!(color_to_position(0, 0, 0), None);
        assert_eq!(color_to_position(20, 5, 5), None);
        assert!(color_to_position(255, 0, 0).is_some());
    }

    #[test]
    fn layer_scales() {
        assert_eq!(Layer::JmaS.to_value(0.0), -3.0);
        assert_eq!(Layer::JmaS.to_value(1.0), 7.0);
        assert!((Layer::AcmapS.to_value(0.0) - 0.01).abs() < 1e-12);
        assert!((Layer::AcmapS.to_value(1.0) - 1000.0).abs() < 1e-9);
        assert!((Layer::VcmapS.to_value(1.0) - 100.0).abs() < 1e-9);
        for l in [Layer::JmaS, Layer::AcmapS, Layer::VcmapS] {
            assert_eq!(Layer::parse(l.as_str()), Some(l));
        }
    }

    #[test]
    fn pga_colour_stops() {
        assert_eq!(pga_color(1.0), "rgb(255, 255, 255)");
        assert_eq!(pga_color(6.0), "rgb(255, 238, 0)");
        assert_eq!(pga_color(5000.0), "rgb(100, 0, 70)");
    }
}
