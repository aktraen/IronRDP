//! Android facts and the one-time first-boot settings.

use std::path::Path;

use tracing::{info, warn};

use crate::sys;

pub const DATA_DIR: &str = "/data/aktraen";
const FIRST_BOOT_MARKER: &str = "/data/aktraen/first-boot.done";

/// (`ro.build.version.release`, `ro.build.version.sdk`).
pub fn version() -> (String, u32) {
    let release = sys::getprop("ro.build.version.release");
    let sdk = sys::getprop("ro.build.version.sdk").parse().unwrap_or_default();
    (release, sdk)
}

/// The launcher that must be the default home, so Home never opens a chooser.
pub fn home_activity(sdk: u32) -> Option<&'static str> {
    match sdk {
        30 => Some("com.android.launcher3/com.bliss.launcher.BlissLauncher"),
        33 => Some("com.android.launcher3/com.android.launcher3.uioverrides.QuickstepLauncher"),
        _ => None,
    }
}

pub async fn apply_hostname(hostname: &str) {
    if let Err(error) = sys::settings_put("global", "device_name", hostname).await {
        warn!(%error, "device_name");
    }
    if let Err(error) = sys::setprop("net.hostname", hostname) {
        warn!(%error, "net.hostname");
    }
}

/// Applies the first-boot settings once; the marker is written only when every step succeeded. Ends by
/// opening Home, which replaces the launcher chooser shown before the default home was set.
pub async fn first_boot(sdk: u32) {
    if Path::new(FIRST_BOOT_MARKER).exists() {
        return;
    }
    let mut steps: Vec<(&str, Vec<&str>)> = vec![
        ("/system/bin/locksettings", vec!["set-disabled", "true"]),
        (
            "/system/bin/settings",
            vec!["put", "global", "stay_on_while_plugged_in", "7"],
        ),
        (
            "/system/bin/settings",
            vec!["put", "global", "captive_portal_mode", "0"],
        ),
        (
            "/system/bin/settings",
            vec!["put", "secure", "show_ime_with_hard_keyboard", "1"],
        ),
        (
            "/system/bin/settings",
            vec!["put", "system", "accelerometer_rotation", "0"],
        ),
        ("/system/bin/wm", vec!["density", "320"]),
    ];
    match home_activity(sdk) {
        Some(home) => steps.push(("/system/bin/cmd", vec!["package", "set-home-activity", home])),
        None => warn!(sdk, "no default home for this SDK"),
    }
    let mut ok = true;
    for (program, args) in &steps {
        match sys::run_async(program, args).await {
            Ok(_) => info!(program, ?args, "first boot"),
            Err(error) => {
                warn!(%error, "first boot step");
                ok = false;
            }
        }
    }
    if home_activity(sdk).is_some() {
        let home = [
            "start",
            "-a",
            "android.intent.action.MAIN",
            "-c",
            "android.intent.category.HOME",
        ];
        if let Err(error) = sys::run_async("/system/bin/am", &home).await {
            warn!(%error, "open home");
        }
    }
    if ok && let Err(error) = std::fs::write(FIRST_BOOT_MARKER, b"") {
        warn!(%error, "first boot marker");
    }
}
