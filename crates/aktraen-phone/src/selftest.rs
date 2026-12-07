//! `aktraen-phone selftest`: one line, `AKTPHONE CAPTURE=… TOUCH=… KEYS=… HELPER=… TRUST=… ADB=…`.
//!
//! The checks need root (framebuffer, input devices, trust store), so the running daemon performs them
//! ([`collect`]) and `selftest`, which may run as the shell user, only asks it over the helper socket.

use std::fs;

use anyhow::ensure;
use serde::{Deserialize, Serialize};

use crate::helper::{HelperLink, Status};
use crate::uinput::{KEYS_NAME, TOUCH_NAME};
use crate::{capture, sys, trust};

/// Each check: `None` when it passed, else why it failed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Report {
    pub capture: Option<String>,
    pub touch: Option<String>,
    pub keys: Option<String>,
    pub helper: Option<String>,
    pub trust: Option<String>,
    pub adb: Option<String>,
}

impl Report {
    fn checks(&self) -> [(&'static str, &Option<String>); 6] {
        [
            ("CAPTURE", &self.capture),
            ("TOUCH", &self.touch),
            ("KEYS", &self.keys),
            ("HELPER", &self.helper),
            ("TRUST", &self.trust),
            ("ADB", &self.adb),
        ]
    }

    /// The report line.
    pub fn line(&self) -> String {
        let parts: Vec<String> = self
            .checks()
            .iter()
            .map(|(name, failure)| format!("{name}={}", if failure.is_none() { "ok" } else { "fail" }))
            .collect();
        format!("AKTPHONE {}", parts.join(" "))
    }

    pub fn failures(&self) -> Vec<String> {
        self.checks()
            .iter()
            .filter_map(|(name, failure)| failure.as_ref().map(|f| format!("{name}: {f}")))
            .collect()
    }

    pub fn ok(&self) -> bool {
        self.checks().iter().all(|(_, failure)| failure.is_none())
    }

    /// Every check failed for the same reason (no daemon).
    pub fn all_failed(reason: &str) -> Self {
        let r = Some(reason.to_owned());
        Self {
            capture: r.clone(),
            touch: r.clone(),
            keys: r.clone(),
            helper: r.clone(),
            trust: r.clone(),
            adb: r,
        }
    }
}

fn verdict(result: anyhow::Result<()>) -> Option<String> {
    result.err().map(|e| format!("{e:#}"))
}

/// The `/proc/bus/input/devices` block of the device named `name`.
fn input_device(name: &str) -> Option<String> {
    let devices = fs::read_to_string("/proc/bus/input/devices").ok()?;
    let needle = format!("N: Name=\"{name}\"");
    devices
        .split("\n\n")
        .find(|block| block.contains(&needle))
        .map(str::to_owned)
}

fn check_touch(status: &Status) -> anyhow::Result<()> {
    ensure!(status.touch, "daemon has no touchscreen");
    let block = input_device(TOUCH_NAME).ok_or_else(|| anyhow::anyhow!("no {TOUCH_NAME} device"))?;
    let direct = block
        .lines()
        .find_map(|l| l.strip_prefix("B: PROP="))
        .and_then(|p| u64::from_str_radix(p.trim(), 16).ok())
        .is_some_and(|p| p & 2 != 0);
    ensure!(direct, "touchscreen is not INPUT_PROP_DIRECT");
    Ok(())
}

fn check_keys(status: &Status) -> anyhow::Result<()> {
    ensure!(status.keys, "daemon has no keyboard");
    ensure!(input_device(KEYS_NAME).is_some(), "no {KEYS_NAME} device");
    Ok(())
}

fn check_capture(status: &Status) -> anyhow::Result<()> {
    capture::check()?;
    ensure!(status.listening, "RDP not serving yet");
    Ok(())
}

fn check_adb() -> anyhow::Result<()> {
    let adbd = sys::getprop("init.svc.adbd");
    let port = sys::getprop("service.adb.tcp.port");
    ensure!(adbd == "running", "adbd is `{adbd}`");
    ensure!(port == "5555", "adb tcp port is `{port}`");
    Ok(())
}

/// Daemon side: runs every check.
pub async fn collect(helper: &HelperLink, status: &Status) -> Report {
    let helper_ok = helper.ping().await;
    let status = status.clone();
    let blocking = tokio::task::spawn_blocking(move || Report {
        capture: verdict(check_capture(&status)),
        touch: verdict(check_touch(&status)),
        keys: verdict(check_keys(&status)),
        helper: None,
        trust: verdict(trust::check().map(drop)),
        adb: verdict(check_adb()),
    })
    .await;
    let mut report = blocking.unwrap_or_else(|e| Report::all_failed(&format!("self-test task: {e}")));
    if !helper_ok {
        report.helper = Some("helper not connected".to_owned());
    }
    report
}

/// Client side: asks the daemon; a daemon that does not answer fails every check.
pub async fn run() -> Report {
    match crate::helper::probe().await {
        Ok(report) => report,
        Err(error) => Report::all_failed(&format!("daemon: {error:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_line() {
        let mut report = Report::default();
        assert_eq!(
            report.line(),
            "AKTPHONE CAPTURE=ok TOUCH=ok KEYS=ok HELPER=ok TRUST=ok ADB=ok"
        );
        assert!(report.ok());
        report.trust = Some("no tmpfs".to_owned());
        assert_eq!(
            report.line(),
            "AKTPHONE CAPTURE=ok TOUCH=ok KEYS=ok HELPER=ok TRUST=fail ADB=ok"
        );
        assert_eq!(report.failures(), vec!["TRUST: no tmpfs".to_owned()]);
        assert!(!Report::all_failed("x").ok());
    }
}
