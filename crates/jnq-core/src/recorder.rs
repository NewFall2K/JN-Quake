//! Feed recorder: keeps the last 20 minutes of the REAL K-MONI shindo feed (one frame per second) in memory. After an
//! event - or a false alarm - it can be written to a `.json.gz` that can be replayed through the detector offline and
//! compared with what other viewers showed at the same moments.
//!
//! Frame = Int16 per station (shindo x 100, -32768 = offline) + what the app listed at that second. The file format
//! (`jn-quake-feed-v1`) is the same one the JavaScript recorder wrote.

use crate::kmoni::ShindoSample;
use crate::util::{iso_utc, js_round};
use base64::Engine as _;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const MAX_FRAMES: usize = 20 * 60;
pub const MISSING: i16 = -32768;

#[derive(Clone)]
struct Frame {
    t: i64,
    a: Vec<i16>,
    shown: Vec<String>,
    cells: usize,
}

#[derive(Default, Clone)]
pub struct Recorder {
    codes: Vec<String>,
    index: HashMap<String, usize>,
    frames: VecDeque<Frame>,
}

impl Recorder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fix the station order (once; like the original, later registrations do not change an open recording).
    pub fn ensure_codes(&mut self, codes: impl FnOnce() -> Vec<String>) -> bool {
        if self.codes.is_empty() {
            self.codes = codes();
            self.index = self.codes.iter().enumerate().map(|(i, c)| (c.clone(), i)).collect();
        }
        !self.codes.is_empty()
    }

    pub fn has_codes(&self) -> bool {
        !self.codes.is_empty()
    }

    pub fn count(&self) -> usize {
        self.frames.len()
    }

    /// `shown` = ids of the regions the app listed after this frame; `cells` = number of map cells it listed.
    pub fn push(&mut self, updates: &[ShindoSample], t: i64, shown: Vec<String>, cells: usize) {
        if self.codes.is_empty() {
            return;
        }
        if self.frames.back().map(|f| f.t) == Some(t) {
            return; // same kmoni frame twice
        }
        let mut a = vec![MISSING; self.codes.len()];
        for u in updates {
            if let (Some(&i), false, Some(v)) = (self.index.get(&u.code), u.is_offline, u.shindo) {
                if v.is_finite() {
                    a[i] = js_round(v * 100.0).clamp(-32767.0, 32767.0) as i16;
                }
            }
        }
        self.frames.push_back(Frame { t, a, shown, cells });
        while self.frames.len() > MAX_FRAMES {
            self.frames.pop_front();
        }
    }

    /// The recording as a `jn-quake-feed-v1` document.
    pub fn document(&self, saved_at_ms: i64) -> serde_json::Value {
        let b64 = base64::engine::general_purpose::STANDARD;
        let frames: Vec<_> = self
            .frames
            .iter()
            .map(|f| {
                let bytes: Vec<u8> = f.a.iter().flat_map(|v| v.to_le_bytes()).collect();
                json!({ "t": f.t, "v": b64.encode(bytes), "shown": f.shown, "cells": f.cells })
            })
            .collect();
        json!({
            "format": "jn-quake-feed-v1",
            "savedAt": iso_utc(saved_at_ms),
            "scale": 100,
            "missing": MISSING,
            "stations": self.codes,
            "frames": frames,
        })
    }

    /// Write the recording to `dir` as `jn-quake-feed-<timestamp>.json.gz`. Returns the file and the frame count,
    /// or `None` when nothing has been recorded yet.
    pub fn save_gz(&self, dir: &Path, saved_at_ms: i64) -> std::io::Result<Option<(PathBuf, usize)>> {
        if self.frames.is_empty() {
            return Ok(None);
        }
        std::fs::create_dir_all(dir)?;
        let doc = self.document(saved_at_ms);
        let name = format!("jn-quake-feed-{}.json.gz", iso_utc(saved_at_ms).replace([':', '.'], "-"));
        let path = dir.join(name);
        let file = std::fs::File::create(&path)?;
        let mut gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        gz.write_all(&serde_json::to_vec(&doc)?)?;
        gz.finish()?;
        Ok(Some((path, self.frames.len())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::io::Read;

    fn s(code: &str, v: Option<f64>, off: bool) -> ShindoSample {
        ShindoSample { code: code.into(), shindo: v, is_offline: off }
    }

    #[test]
    fn records_dedupes_caps_and_roundtrips() {
        let mut r = Recorder::new();
        r.push(&[s("A", Some(1.0), false)], 1, vec![], 0);
        assert_eq!(r.count(), 0, "nothing is recorded before the station order is known");
        r.ensure_codes(|| vec!["A".into(), "B".into(), "C".into()]);
        r.push(&[s("A", Some(-1.234), false), s("B", None, true), s("ZZ", Some(3.0), false)], 1000, vec!["東京都".into()], 2);
        r.push(&[s("A", Some(0.0), false)], 1000, vec![], 0); // same frame time: ignored
        assert_eq!(r.count(), 1);

        let doc = r.document(0);
        assert_eq!(doc["format"], "jn-quake-feed-v1");
        let b = base64::engine::general_purpose::STANDARD.decode(doc["frames"][0]["v"].as_str().unwrap()).unwrap();
        let v: Vec<i16> = b.chunks(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(v, vec![-123, MISSING, MISSING]); // C was not in the update at all
        assert_eq!(doc["frames"][0]["shown"][0], "東京都");

        for t in 0..(MAX_FRAMES as i64 + 50) {
            r.push(&[s("A", Some(1.0), false)], 5000 + t * 1000, vec![], 0);
        }
        assert_eq!(r.count(), MAX_FRAMES);
    }

    #[test]
    fn saves_a_readable_gzip() {
        let mut r = Recorder::new();
        assert!(r.save_gz(&std::env::temp_dir(), 0).unwrap().is_none());
        r.ensure_codes(|| vec!["A".into()]);
        r.push(&[s("A", Some(2.5), false)], 1000, vec![], 0);
        let dir = std::env::temp_dir().join(format!("jnq-rec-{}", std::process::id()));
        let (path, n) = r.save_gz(&dir, 1_700_000_000_123).unwrap().unwrap();
        assert_eq!(n, 1);
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), "jn-quake-feed-2023-11-14T22-13-20-123Z.json.gz");
        let mut text = String::new();
        GzDecoder::new(std::fs::File::open(&path).unwrap()).read_to_string(&mut text).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["savedAt"], "2023-11-14T22:13:20.123Z");
        std::fs::remove_dir_all(dir).ok();
    }
}
