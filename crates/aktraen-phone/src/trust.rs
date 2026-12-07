//! The system trust store: a tmpfs over `/system/etc/security/cacerts` mounted before zygote, fed from a
//! cache under `/data/aktraen/cacerts`, so a proxy CA added at runtime is trusted on the next handshake.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use base64::Engine as _;
use md5::{Digest as _, Md5};

use crate::sys;

pub const SYSTEM_CACERTS: &str = "/system/etc/security/cacerts";
pub const CACHE_CACERTS: &str = "/data/aktraen/cacerts";
const SEEDED_MARKER: &str = ".seeded";

/// Reads one DER TLV at the start of `input`: returns (tag, whole TLV, the rest).
fn der_tlv(input: &[u8]) -> anyhow::Result<(u8, &[u8], &[u8])> {
    let tag = *input.first().context("DER: empty")?;
    let first = *input.get(1).context("DER: no length")?;
    let (len, header) = if first < 0x80 {
        (usize::from(first), 2)
    } else {
        let count = usize::from(first & 0x7f);
        ensure!((1..=4).contains(&count), "DER: bad length form");
        let bytes = input.get(2..2 + count).context("DER: short length")?;
        let len = bytes.iter().fold(0usize, |acc, b| (acc << 8) | usize::from(*b));
        (len, 2 + count)
    };
    let end = header.checked_add(len).context("DER: length overflow")?;
    ensure!(input.len() >= end, "DER: truncated");
    let (whole, rest) = input.split_at(end);
    Ok((tag, whole, rest))
}

fn der_contents(tlv: &[u8]) -> &[u8] {
    let first = tlv.get(1).copied().unwrap_or(0);
    let header = if first < 0x80 { 2 } else { 2 + usize::from(first & 0x7f) };
    tlv.get(header..).unwrap_or_default()
}

/// The DER bytes of the certificate's subject Name, exactly as encoded in the certificate.
pub fn subject_der(cert: &[u8]) -> anyhow::Result<&[u8]> {
    let (tag, certificate, _) = der_tlv(cert)?;
    ensure!(tag == 0x30, "certificate is not a SEQUENCE");
    let (tag, tbs, _) = der_tlv(der_contents(certificate))?;
    ensure!(tag == 0x30, "tbsCertificate is not a SEQUENCE");
    let mut rest = der_contents(tbs);
    let (tag, _, after) = der_tlv(rest)?;
    if tag == 0xa0 {
        rest = after;
    }
    // serialNumber, signature, issuer, validity, then subject.
    for _ in 0..4 {
        let (_, _, after) = der_tlv(rest)?;
        rest = after;
    }
    let (tag, subject, _) = der_tlv(rest)?;
    ensure!(tag == 0x30, "subject is not a SEQUENCE");
    Ok(subject)
}

/// OpenSSL's `subject_hash_old`: the first four bytes of MD5 over the DER subject, little-endian, as hex.
pub fn subject_hash_old(cert: &[u8]) -> anyhow::Result<String> {
    let digest = Md5::digest(subject_der(cert)?);
    let mut first = [0u8; 4];
    first.copy_from_slice(digest.get(..4).context("md5")?);
    Ok(format!("{:08x}", u32::from_le_bytes(first)))
}

/// Accepts a certificate as PEM or DER and returns its DER.
pub fn parse_certificate(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let der = if let Some(start) = find(bytes, BEGIN.as_bytes()) {
        let body = &bytes[start + BEGIN.len()..];
        let end = find(body, END.as_bytes()).context("PEM: no END line")?;
        let b64: Vec<u8> = body[..end]
            .iter()
            .copied()
            .filter(|b| !b.is_ascii_whitespace())
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .context("PEM: bad base64")?
    } else {
        bytes.to_vec()
    };
    subject_der(&der).context("not an X.509 certificate")?;
    Ok(der)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub fn to_pem(der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(&String::from_utf8_lossy(line));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

/// The file name the store uses for `der` in `dir`: `<hash>.<n>`, reusing a file that holds the same
/// certificate, else the first free `n`.
pub fn store_name(dir: &Path, der: &[u8]) -> anyhow::Result<(String, bool)> {
    let hash = subject_hash_old(der)?;
    for n in 0..16 {
        let name = format!("{hash}.{n}");
        match fs::read(dir.join(&name)) {
            Ok(existing) => {
                if parse_certificate(&existing).is_ok_and(|e| e == der) {
                    return Ok((name, true));
                }
            }
            Err(_) => return Ok((name, false)),
        }
    }
    bail!("no free name for {hash}")
}

fn place(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    fs::write(path, contents).with_context(|| format!("write {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).context("chmod")?;
    sys::chown_root(path)?;
    if path.starts_with(SYSTEM_CACERTS) {
        sys::set_selinux_label(path, sys::SYSTEM_FILE_LABEL)?;
    }
    Ok(())
}

/// Trusts `der` system-wide now (tmpfs) and on later boots (cache). Returns the store file name.
pub fn install_ca(der: &[u8]) -> anyhow::Result<String> {
    let pem = to_pem(der);
    let mut placed = None;
    for dir in [SYSTEM_CACERTS, CACHE_CACERTS] {
        let dir = Path::new(dir);
        let (name, present) = store_name(dir, der)?;
        if !present {
            place(&dir.join(&name), pem.as_bytes())?;
        }
        placed.get_or_insert(name);
    }
    placed.context("no store")
}

fn store_files(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("list {}", dir.display()))?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| !t.is_dir()))
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .collect();
    files.sort();
    Ok(files)
}

/// The `post-fs-data` step: seed the cache once, mount the tmpfs, copy the cache into it.
pub fn trust_mount() -> anyhow::Result<usize> {
    let system = Path::new(SYSTEM_CACERTS);
    let cache = Path::new(CACHE_CACERTS);
    ensure!(!sys::is_tmpfs_mount(SYSTEM_CACERTS), "trust store already mounted");
    fs::create_dir_all(cache).context("create cache")?;
    if !cache.join(SEEDED_MARKER).exists() {
        for file in store_files(system)? {
            if let Some(name) = file.file_name() {
                fs::copy(&file, cache.join(name)).with_context(|| format!("seed {}", file.display()))?;
            }
        }
        fs::write(cache.join(SEEDED_MARKER), b"").context("seed marker")?;
    }
    let files = store_files(cache)?;
    ensure!(!files.is_empty(), "empty cache: keeping the image store");
    sys::mount(
        "tmpfs",
        system,
        "tmpfs",
        libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
        Some("mode=0755,uid=0,gid=0"),
    )?;
    let copied = (|| -> anyhow::Result<usize> {
        sys::set_selinux_label(system, sys::SYSTEM_FILE_LABEL)?;
        for file in &files {
            let name = file.file_name().context("file name")?;
            let bytes = fs::read(file).with_context(|| format!("read {}", file.display()))?;
            place(&system.join(name), &bytes)?;
        }
        Ok(files.len())
    })();
    if copied.is_err() {
        let _ = sys::umount(system);
    }
    copied
}

/// What `selftest` reports for TRUST.
pub fn check() -> anyhow::Result<usize> {
    ensure!(sys::is_tmpfs_mount(SYSTEM_CACERTS), "no tmpfs on {SYSTEM_CACERTS}");
    let files = store_files(Path::new(SYSTEM_CACERTS))?;
    ensure!(files.len() >= 50, "only {} CAs in the store", files.len());
    for file in &files {
        let label = sys::selinux_label(file).unwrap_or_default();
        ensure!(label == sys::SYSTEM_FILE_LABEL, "{} labelled `{label}`", file.display());
    }
    let cached = store_files(Path::new(CACHE_CACERTS))?.len();
    ensure!(cached >= files.len(), "cache holds {cached} of {} CAs", files.len());
    Ok(files.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_PEM: &str = include_str!("../tests/fixtures/ca.pem");
    const FIXTURE_HASH: &str = include_str!("../tests/fixtures/ca.subject_hash_old");
    const FIXTURE2_PEM: &str = include_str!("../tests/fixtures/ca2.pem");
    const FIXTURE2_HASH: &str = include_str!("../tests/fixtures/ca2.subject_hash_old");

    #[test]
    fn subject_hash_old_matches_openssl() {
        for (pem, hash) in [(FIXTURE_PEM, FIXTURE_HASH), (FIXTURE2_PEM, FIXTURE2_HASH)] {
            let der = parse_certificate(pem.as_bytes()).unwrap();
            assert_eq!(subject_hash_old(&der).unwrap(), hash.trim());
            let again = parse_certificate(&der).unwrap();
            assert_eq!(again, der);
            assert_eq!(parse_certificate(to_pem(&der).as_bytes()).unwrap(), der);
        }
    }

    #[test]
    fn refuses_non_certificates() {
        assert!(parse_certificate(b"hello").is_err());
        assert!(parse_certificate(b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n").is_err());
        assert!(parse_certificate(&[0x30, 0x82, 0xff]).is_err());
    }

    #[test]
    fn store_names_reuse_and_skip() {
        let dir = std::env::temp_dir().join(format!("aktraen-phone-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let der = parse_certificate(FIXTURE_PEM.as_bytes()).unwrap();
        let hash = FIXTURE_HASH.trim();
        assert_eq!(store_name(&dir, &der).unwrap(), (format!("{hash}.0"), false));
        fs::write(dir.join(format!("{hash}.0")), "other").unwrap();
        assert_eq!(store_name(&dir, &der).unwrap(), (format!("{hash}.1"), false));
        fs::write(dir.join(format!("{hash}.1")), to_pem(&der)).unwrap();
        assert_eq!(store_name(&dir, &der).unwrap(), (format!("{hash}.1"), true));
        fs::remove_dir_all(&dir).unwrap();
    }
}
