//! The colour settings folder (`colors.json` + one `<preset>.json` per custom preset).
//!
//! Lives in the app's data directory (`%APPDATA%\com.jnquake.app\colors` on Windows), NOT next to the program: the
//! install folder is read-only. The UI keeps a synchronous in-memory copy (`ui/src/platform.js`), loaded from the
//! boot script at startup and written through to here, so the existing colour/preset code did not have to become async.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

include!(concat!(env!("OUT_DIR"), "/seeds.rs"));

const SEEDED_MARKER: &str = ".seeded-v1";
const MAX_FILE_BYTES: usize = 1024 * 1024;

/// Only plain `<name>.json` files directly inside the colours folder. The names come from the webview, so be strict.
pub fn is_safe_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 200 || !name.to_lowercase().ends_with(".json") {
        return false;
    }
    if name.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c)) {
        return false;
    }
    let stem = &name[..name.len() - 5];
    if stem.is_empty() || stem.starts_with('.') || stem.ends_with('.') || stem.starts_with(' ') || stem.ends_with(' ') {
        return false;
    }
    // Windows reserved device names (CON, NUL, COM1 ...), with or without an extension
    let first = stem.split('.').next().unwrap_or("").to_uppercase();
    let reserved = matches!(first.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (first.len() == 4 && (first.starts_with("COM") || first.starts_with("LPT")) && first.as_bytes()[3].is_ascii_digit() && first.as_bytes()[3] != b'0');
    !reserved
}

#[derive(Clone)]
pub struct ColorStore {
    dir: PathBuf,
}

impl ColorStore {
    /// Creates the folder and, on the very first run, copies the shipped presets in (never overwrites, and does not
    /// bring back presets the user deleted later).
    pub fn open(dir: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let marker = dir.join(SEEDED_MARKER);
        if !marker.exists() {
            for (name, bytes) in COLOR_SEEDS {
                let p = dir.join(name);
                if !p.exists() {
                    std::fs::write(p, bytes)?;
                }
            }
            std::fs::write(marker, b"")?;
        }
        Ok(ColorStore { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Every `*.json` file: name -> text. Unreadable / non-UTF-8 / oversized files are skipped.
    pub fn read_all(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !is_safe_name(&name) {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(e.path()) {
                    if text.len() <= MAX_FILE_BYTES {
                        out.insert(name, text);
                    }
                }
            }
        }
        out
    }

    fn path(&self, name: &str) -> Result<PathBuf, String> {
        if is_safe_name(name) {
            Ok(self.dir.join(name))
        } else {
            Err(format!("not an allowed file name: {name:?}"))
        }
    }

    /// Write via a temp file + rename so a crash mid-write cannot leave a half-written preset.
    pub fn write(&self, name: &str, content: &str) -> Result<(), String> {
        if content.len() > MAX_FILE_BYTES {
            return Err("file too large".into());
        }
        let path = self.path(name)?;
        let tmp = self.dir.join(format!(".{}.tmp", std::process::id()));
        std::fs::write(&tmp, content).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        })
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        match std::fs::remove_file(self.path(name)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let (a, b) = (self.path(from)?, self.path(to)?);
        std::fs::rename(a, b).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jnq-colors-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn rejects_anything_that_could_escape_the_folder() {
        for bad in ["", ".json", "..json", "../x.json", "a/b.json", "a\\b.json", "C:x.json", "x.txt", "x.json.exe", "CON.json", "nul.json",
                    "COM1.json", "lpt9.json", "con.foo.json", "a\0b.json", "a?.json", " x .json", "x..json", &"a".repeat(300)] {
            assert!(!is_safe_name(bad), "{bad:?} must be rejected");
        }
        for good in ["colors.json", "Kiwi Monitor Scheme, 3rd Edition.json", "TV Style [テレビ] + kotoho7.json", "COM0.json", "console.json", "a.b.json"] {
            assert!(is_safe_name(good), "{good:?} must be accepted");
        }
    }

    #[test]
    fn seeds_once_then_reads_writes_renames_deletes() {
        let d = tmp("a");
        let s = ColorStore::open(d.clone()).unwrap();
        let seeded = s.read_all();
        assert!(seeded.contains_key("colors.json"), "ships a default colors.json: {:?}", seeded.keys().collect::<Vec<_>>());
        assert!(seeded.len() >= 5);
        assert!(seeded.values().all(|t| serde_json::from_str::<serde_json::Value>(t).is_ok()), "seeds are valid JSON");

        s.write("mine.json", r#"{"name":"mine"}"#).unwrap();
        s.write("mine.json", r#"{"name":"mine2"}"#).unwrap(); // overwrite
        assert_eq!(s.read_all()["mine.json"], r#"{"name":"mine2"}"#);
        s.rename("mine.json", "renamed.json").unwrap();
        assert!(!s.read_all().contains_key("mine.json") && s.read_all().contains_key("renamed.json"));
        s.delete("renamed.json").unwrap();
        s.delete("renamed.json").unwrap(); // already gone: fine
        assert!(s.write("../evil.json", "x").is_err() && s.delete("../evil.json").is_err() && s.rename("colors.json", "../x.json").is_err());
        assert!(s.write("big.json", &"x".repeat(MAX_FILE_BYTES + 1)).is_err());
        assert!(std::fs::read_dir(&d).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".tmp")), "no temp files left behind");

        // a preset the user deleted must NOT come back at the next start
        s.delete("kotoho7.json").unwrap();
        let again = ColorStore::open(d.clone()).unwrap();
        assert!(!again.read_all().contains_key("kotoho7.json"));
        std::fs::remove_dir_all(d).ok();
    }
}
