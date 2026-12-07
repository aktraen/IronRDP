//! The guest document the lab builder puts on the `cidata` CD (file `user-data`), and its saved copy.

use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use anyhow::{Context as _, bail, ensure};

pub const DOCUMENT_HEADER: &str = "#aktraen-fixed-guest v1";
pub const SAVED_CONFIG: &str = "/data/aktraen/config";
pub const VOLUME_LABEL: &str = "cidata";
const LABEL_OFFSET: u64 = 32808;
const CIDATA_MOUNT: &str = "/dev/aktraen-cidata";
/// KubeVirt's NoCloud disk names the document `user-data` (Rock Ridge/Joliet names; plain ISO9660 as fallback).
const DOCUMENT_NAMES: [&str; 3] = ["user-data", "USER-DATA", "USER_DAT"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProxyMode {
    #[default]
    Auto,
    Manual,
}

impl ProxyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GuestConfig {
    pub hostname: Option<String>,
    pub proxy: ProxyMode,
}

impl GuestConfig {
    /// Parses the `cidata` document: the header line, `hostname <name>`, optionally `proxy auto|manual`.
    pub fn parse(document: &str) -> anyhow::Result<Self> {
        let mut lines = document.lines().map(str::trim);
        ensure!(
            lines.next() == Some(DOCUMENT_HEADER),
            "first line is not `{DOCUMENT_HEADER}`"
        );
        let mut config = Self::default();
        for line in lines {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let value = value.trim();
            match key {
                "hostname" => {
                    ensure!(valid_hostname(value), "invalid hostname `{value}`");
                    config.hostname = Some(value.to_owned());
                }
                "proxy" => {
                    config.proxy = match value {
                        "auto" => ProxyMode::Auto,
                        "manual" => ProxyMode::Manual,
                        other => bail!("invalid proxy mode `{other}`"),
                    }
                }
                _ => {}
            }
        }
        ensure!(config.hostname.is_some(), "no hostname line");
        Ok(config)
    }

    pub fn to_document(&self) -> String {
        let mut out = format!("{DOCUMENT_HEADER}\n");
        if let Some(hostname) = &self.hostname {
            out.push_str(&format!("hostname {hostname}\n"));
        }
        out.push_str(&format!("proxy {}\n", self.proxy.as_str()));
        out
    }

    /// The saved config, or the defaults (no hostname, proxy auto) when there is none.
    pub fn load_saved() -> Self {
        fs::read_to_string(SAVED_CONFIG)
            .ok()
            .and_then(|doc| Self::parse(&doc).ok())
            .unwrap_or_default()
    }
}

fn valid_hostname(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        && !name.starts_with('-')
}

/// Whether the ISO9660 volume label (32 bytes at 32808) of `device` is `cidata`.
pub fn has_cidata_label(device: &Path) -> bool {
    let read = || -> std::io::Result<[u8; 32]> {
        let mut file = fs::File::open(device)?;
        file.seek(SeekFrom::Start(LABEL_OFFSET))?;
        let mut label = [0u8; 32];
        file.read_exact(&mut label)?;
        Ok(label)
    };
    read().is_ok_and(|label| label_matches(&label))
}

pub fn label_matches(label: &[u8]) -> bool {
    let end = label.iter().rposition(|b| *b != b' ' && *b != 0).map_or(0, |i| i + 1);
    label
        .get(..end)
        .is_some_and(|l| l.eq_ignore_ascii_case(VOLUME_LABEL.as_bytes()))
}

/// Finds the `cidata` CD among `/dev/block/vd[b-z]`, reads its `user-data` document and saves it.
pub fn read_cidata_and_save() -> anyhow::Result<GuestConfig> {
    let device = (b'b'..=b'z')
        .map(|c| format!("/dev/block/vd{}", char::from(c)))
        .map(std::path::PathBuf::from)
        .filter(|p| p.exists())
        .find(|p| has_cidata_label(p))
        .context("no cidata disk")?;
    let document = crate::sys::with_mount(&device, Path::new(CIDATA_MOUNT), "iso9660", true, |dir| {
        DOCUMENT_NAMES
            .iter()
            .find_map(|name| fs::read_to_string(dir.join(name)).ok())
            .context("no `user-data` file on the cidata disk")
    })??;
    let config = GuestConfig::parse(&document)?;
    if let Some(dir) = Path::new(SAVED_CONFIG).parent() {
        fs::create_dir_all(dir).context("create /data/aktraen")?;
    }
    fs::write(SAVED_CONFIG, config.to_document()).context("save config")?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_cidata_document() {
        let config = GuestConfig::parse("#aktraen-fixed-guest v1\nhostname phone-1\nproxy manual\n").unwrap();
        assert_eq!(config.hostname.as_deref(), Some("phone-1"));
        assert_eq!(config.proxy, ProxyMode::Manual);
    }

    #[test]
    fn proxy_defaults_to_auto_and_unknown_keys_are_ignored() {
        let config = GuestConfig::parse("#aktraen-fixed-guest v1\r\nhostname p2\r\nfuture thing\r\n\r\n").unwrap();
        assert_eq!(config.hostname.as_deref(), Some("p2"));
        assert_eq!(config.proxy, ProxyMode::Auto);
    }

    #[test]
    fn refuses_bad_documents() {
        assert!(GuestConfig::parse("hostname phone-1\n").is_err());
        assert!(GuestConfig::parse("#aktraen-fixed-guest v2\nhostname phone-1\n").is_err());
        assert!(GuestConfig::parse("#aktraen-fixed-guest v1\nproxy auto\n").is_err());
        assert!(GuestConfig::parse("#aktraen-fixed-guest v1\nhostname a b;c\n").is_err());
        assert!(GuestConfig::parse("#aktraen-fixed-guest v1\nhostname p\nproxy sometimes\n").is_err());
    }

    #[test]
    fn saved_document_round_trips() {
        let config = GuestConfig {
            hostname: Some("phone-1".to_owned()),
            proxy: ProxyMode::Manual,
        };
        assert_eq!(GuestConfig::parse(&config.to_document()).unwrap(), config);
    }

    #[test]
    fn volume_label_match() {
        let mut label = [b' '; 32];
        label[..6].copy_from_slice(b"cidata");
        assert!(label_matches(&label));
        label[..6].copy_from_slice(b"CIDATA");
        assert!(label_matches(&label));
        label[..6].copy_from_slice(b"config");
        assert!(!label_matches(&label));
        assert!(!label_matches(&[0u8; 32]));
    }
}
