//! Thin wrappers over the Linux and Android system calls and tools the daemon uses.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, bail};

pub const SYSTEM_FILE_LABEL: &str = "u:object_r:system_file:s0";

fn cpath(path: &Path) -> anyhow::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).context("path holds a NUL byte")
}

fn check(ret: libc::c_int, what: &str) -> anyhow::Result<()> {
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error()).with_context(|| what.to_owned())
    }
}

pub fn mount(
    source: &str,
    target: &Path,
    fstype: &str,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> anyhow::Result<()> {
    let source = CString::new(source).context("mount source")?;
    let target_c = cpath(target)?;
    let fstype = CString::new(fstype).context("mount type")?;
    let data = data.map(CString::new).transpose().context("mount data")?;
    let data_ptr = data
        .as_ref()
        .map_or(core::ptr::null(), |d| d.as_ptr().cast::<libc::c_void>());
    // SAFETY: every pointer is a valid NUL-terminated string (or null for data) that outlives the call.
    let ret = unsafe { libc::mount(source.as_ptr(), target_c.as_ptr(), fstype.as_ptr(), flags, data_ptr) };
    check(ret, &format!("mount {}", target.display()))
}

pub fn umount(target: &Path) -> anyhow::Result<()> {
    let target_c = cpath(target)?;
    // SAFETY: `target_c` is a valid NUL-terminated string that outlives the call.
    let ret = unsafe { libc::umount2(target_c.as_ptr(), libc::MNT_DETACH) };
    check(ret, &format!("umount {}", target.display()))
}

/// Mounts `device` on `dir` (created if needed), runs `f`, then unmounts.
pub fn with_mount<T>(
    device: &Path,
    dir: &Path,
    fstype: &str,
    read_only: bool,
    f: impl FnOnce(&Path) -> T,
) -> anyhow::Result<T> {
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let flags = if read_only { libc::MS_RDONLY } else { 0 };
    mount(&device.to_string_lossy(), dir, fstype, flags, None)?;
    let out = f(dir);
    if let Err(error) = umount(dir) {
        tracing::warn!(%error, "unmount");
    }
    let _ = fs::remove_dir(dir);
    Ok(out)
}

pub fn chown_root(path: &Path) -> anyhow::Result<()> {
    let c = cpath(path)?;
    // SAFETY: `c` is a valid NUL-terminated string that outlives the call.
    let ret = unsafe { libc::lchown(c.as_ptr(), 0, 0) };
    check(ret, &format!("chown {}", path.display()))
}

pub fn set_selinux_label(path: &Path, label: &str) -> anyhow::Result<()> {
    let c = cpath(path)?;
    let name = c"security.selinux";
    let mut value = label.as_bytes().to_vec();
    value.push(0);
    // SAFETY: `c` and `name` are valid NUL-terminated strings; `value` is a live buffer of the given length.
    let ret = unsafe {
        libc::lsetxattr(
            c.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast::<libc::c_void>(),
            value.len(),
            0,
        )
    };
    check(ret, &format!("label {}", path.display()))
}

pub fn selinux_label(path: &Path) -> Option<String> {
    let c = cpath(path).ok()?;
    let name = c"security.selinux";
    let mut buf = [0u8; 256];
    // SAFETY: `c` and `name` are valid NUL-terminated strings; `buf` is a live buffer of the given length.
    let ret = unsafe {
        libc::lgetxattr(
            c.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len(),
        )
    };
    let len = usize::try_from(ret).ok()?;
    let value = buf.get(..len)?;
    let end = value.iter().position(|b| *b == 0).unwrap_or(value.len());
    String::from_utf8(value.get(..end)?.to_vec()).ok()
}

/// Whether `dir` is the mount point of a tmpfs (per `/proc/mounts`).
pub fn is_tmpfs_mount(dir: &str) -> bool {
    fs::read_to_string("/proc/mounts").is_ok_and(|mounts| {
        mounts.lines().any(|line| {
            let mut fields = line.split_whitespace();
            let _source = fields.next();
            fields.next() == Some(dir) && fields.next() == Some("tmpfs")
        })
    })
}

/// Runs an Android tool and returns its stdout; a non-zero exit is an error carrying stderr.
pub fn run(program: &str, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("run {program}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        bail!(
            "{program} {}: {} {}{}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim(),
            stdout.trim()
        );
    }
    Ok(stdout)
}

pub async fn run_async(program: &str, args: &[&str]) -> anyhow::Result<String> {
    let out = tokio::process::Command::new(program)
        .args(args)
        .output()
        .await
        .with_context(|| format!("run {program}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        bail!(
            "{program} {}: {} {}{}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim(),
            stdout.trim()
        );
    }
    Ok(stdout)
}

pub fn getprop(name: &str) -> String {
    run("/system/bin/getprop", &[name])
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

pub fn setprop(name: &str, value: &str) -> anyhow::Result<()> {
    run("/system/bin/setprop", &[name, value]).map(drop)
}

pub async fn settings_put(namespace: &str, key: &str, value: &str) -> anyhow::Result<()> {
    run_async("/system/bin/settings", &["put", namespace, key, value])
        .await
        .map(drop)
}
