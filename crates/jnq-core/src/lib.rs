//! JN-Quake core.
//!
//! Everything here is plain Rust with no UI toolkit dependency, so it can be tested on its own and used from the
//! Tauri shell (or anything else):
//!  * [`kmoni`]    – decode the K-MONI real-time GIFs (colour -> shindo / PGA / PGV)
//!  * [`shake`]    – the region shake detector (port of KyoshinEewViewer's engine)
//!  * [`recorder`] – 20-minute ring buffer of the feed, saved as `.json.gz`
//!  * [`poller`]   – the 1 Hz K-MONI download loop (feature `net`)

pub mod kmoni;
pub mod recorder;
pub mod shake;
pub mod util;

#[cfg(feature = "net")]
pub mod poller;
