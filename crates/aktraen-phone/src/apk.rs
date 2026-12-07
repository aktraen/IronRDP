//! APK drop: `apk_begin` / `apk_chunk` / `apk_end` stream a file to `/data/local/tmp`, checked by size
//! and SHA-256 before `pm install -r -g`.

use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use sha2::{Digest as _, Sha256};

pub const UPLOAD_DIR: &str = "/data/local/tmp";
pub const MAX_APK_SIZE: u64 = 1024 * 1024 * 1024;

pub struct ApkUpload {
    name: String,
    size: u64,
    expected: [u8; 32],
    received: u64,
    hasher: Sha256,
    file: File,
    path: PathBuf,
}

fn parse_sha256(hex: &str) -> anyhow::Result<[u8; 32]> {
    let hex = hex.trim();
    ensure!(hex.len() == 64, "sha256 must be 64 hex digits");
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        let pair = hex.get(2 * i..2 * i + 2).context("sha256 hex")?;
        *byte = u8::from_str_radix(pair, 16).context("sha256 is not hex")?;
    }
    Ok(out)
}

impl ApkUpload {
    pub fn begin(dir: &Path, name: &str, size: u64, sha256: &str) -> anyhow::Result<Self> {
        ensure!(size > 0, "empty APK");
        ensure!(size <= MAX_APK_SIZE, "APK larger than {MAX_APK_SIZE} bytes");
        let expected = parse_sha256(sha256)?;
        let path = dir.join("aktraen-upload.apk");
        let file = File::create(&path).with_context(|| format!("create {}", path.display()))?;
        Ok(Self {
            name: name.to_owned(),
            size,
            expected,
            received: 0,
            hasher: Sha256::new(),
            file,
            path,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn received(&self) -> u64 {
        self.received
    }

    /// Appends one chunk; refuses data past the announced size.
    pub fn chunk(&mut self, data: &[u8]) -> anyhow::Result<u64> {
        let len = u64::try_from(data.len()).context("chunk length")?;
        let total = self.received.checked_add(len).context("size overflow")?;
        if total > self.size {
            self.discard();
            bail!("received {total} bytes, more than the announced {}", self.size);
        }
        if let Err(error) = self.file.write_all(data) {
            self.discard();
            return Err(error).context("write APK");
        }
        self.hasher.update(data);
        self.received = total;
        Ok(total)
    }

    /// Checks size and hash; on success returns the file path, else deletes the file.
    pub fn finish(mut self) -> anyhow::Result<PathBuf> {
        if self.received != self.size {
            self.discard();
            bail!("received {} of {} bytes", self.received, self.size);
        }
        let digest: [u8; 32] = self.hasher.clone().finalize().into();
        if digest != self.expected {
            self.discard();
            bail!("SHA-256 mismatch");
        }
        self.file.flush().context("flush APK")?;
        Ok(self.path.clone())
    }

    pub fn discard(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Installs the checked APK, then deletes it. Returns `pm`'s answer.
pub async fn install(path: &Path) -> anyhow::Result<String> {
    let path_str = path.to_string_lossy().into_owned();
    let result = crate::sys::run_async("/system/bin/pm", &["install", "-r", "-g", &path_str]).await;
    let _ = fs::remove_file(path);
    let out = result?;
    ensure!(out.contains("Success"), "pm install: {}", out.trim());
    Ok(out.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aktraen-phone-apk-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha256_hex(data: &[u8]) -> String {
        Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn reassembles_chunks() {
        let dir = temp_dir("ok");
        let data: Vec<u8> = (0..10_000u32).map(|i| u8::try_from(i % 251).unwrap()).collect();
        let mut upload = ApkUpload::begin(&dir, "app.apk", 10_000, &sha256_hex(&data)).unwrap();
        for chunk in data.chunks(3_333) {
            upload.chunk(chunk).unwrap();
        }
        assert_eq!(upload.received(), 10_000);
        let path = upload.finish().unwrap();
        assert_eq!(fs::read(&path).unwrap(), data);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_a_bad_hash_and_deletes_the_file() {
        let dir = temp_dir("hash");
        let mut upload = ApkUpload::begin(&dir, "app.apk", 3, &sha256_hex(b"abd")).unwrap();
        upload.chunk(b"abc").unwrap();
        let path = dir.join("aktraen-upload.apk");
        assert!(path.exists());
        let error = upload.finish().unwrap_err();
        assert!(error.to_string().contains("SHA-256"));
        assert!(!path.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_wrong_sizes() {
        let dir = temp_dir("size");
        let mut upload = ApkUpload::begin(&dir, "app.apk", 3, &sha256_hex(b"abc")).unwrap();
        assert!(upload.chunk(b"abcd").is_err());
        let mut upload = ApkUpload::begin(&dir, "app.apk", 3, &sha256_hex(b"abc")).unwrap();
        upload.chunk(b"ab").unwrap();
        assert!(upload.finish().is_err());
        assert!(ApkUpload::begin(&dir, "app.apk", 0, &sha256_hex(b"")).is_err());
        assert!(ApkUpload::begin(&dir, "app.apk", 3, "zz").is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
