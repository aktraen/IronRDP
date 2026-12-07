//! `aktraen-phone`: the Android phone daemon behind learn's phone window.
//!
//! An RDP server (TLS, RemoteFX) over the framebuffer, a uinput touchscreen fed by MS-RDPEI and the RDP mouse,
//! a uinput keyboard, and the `AKTPHONE` dynamic channel (keys, rotation, clipboard, text, APK drop, proxy
//! state). A Java helper run with `app_process` does what needs the Android framework (clipboard, text,
//! rotation callbacks). Linux/Android only.

pub mod android;
pub mod apk;
pub mod capture;
pub mod channel;
pub mod config;
pub mod helper;
pub mod input;
pub mod keymap;
pub mod proxy;
pub mod selftest;
pub mod serve;
pub mod sys;
pub mod tls;
pub mod touch;
pub mod trust;
pub mod uinput;

/// Logs to `/data/aktraen/<file_name>` (stderr if it cannot be opened); `truncate` keeps one previous log as `.1`.
pub fn init_logging(file_name: &str, truncate: bool) {
    use std::fs::{self, OpenOptions};

    let path = format!("{}/{file_name}", android::DATA_DIR);
    let _ = fs::create_dir_all(android::DATA_DIR);
    if truncate {
        let _ = fs::rename(&path, format!("{path}.1"));
    }
    let level = std::env::var("AKTRAEN_PHONE_LOG")
        .ok()
        .and_then(|l| l.parse().ok())
        .unwrap_or(tracing::Level::INFO);
    let builder = tracing_subscriber::fmt().with_max_level(level).with_ansi(false);
    match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => builder.with_writer(std::sync::Mutex::new(file)).init(),
        Err(_) => builder.with_writer(std::io::stderr).init(),
    }
}
