//! The RDP TLS identity: a self-signed ECDSA P-256 certificate made at first boot and kept under `/data/aktraen`.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const CERT_FILE: &str = "rdp-cert.der";
const KEY_FILE: &str = "rdp-key.der";

/// Loads the identity from `dir`, creating it on first use.
pub fn load_or_create(dir: &Path) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let cert_path = dir.join(CERT_FILE);
    let key_path = dir.join(KEY_FILE);
    if let (Ok(cert), Ok(key)) = (fs::read(&cert_path), fs::read(&key_path))
        && !cert.is_empty()
        && !key.is_empty()
    {
        return Ok((cert, key));
    }
    let hostname = crate::sys::getprop("net.hostname");
    let name = if hostname.is_empty() {
        "aktraen-phone".to_owned()
    } else {
        hostname
    };
    let certified = rcgen::generate_simple_self_signed(vec![name]).context("generate TLS identity")?;
    let cert = certified.cert.der().to_vec();
    let key = certified.signing_key.serialize_der();
    fs::create_dir_all(dir).context("create identity dir")?;
    fs::write(&key_path, &key).context("write key")?;
    fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).context("chmod key")?;
    fs::write(&cert_path, &cert).context("write cert")?;
    Ok((cert, key))
}

pub fn acceptor_from(cert: Vec<u8>, key: Vec<u8>) -> anyhow::Result<TlsAcceptor> {
    let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .context("TLS versions")?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
        )
        .context("TLS identity")?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub fn acceptor(dir: &Path) -> anyhow::Result<TlsAcceptor> {
    let (cert, key) = load_or_create(dir)?;
    acceptor_from(cert, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_made_once_and_accepted_by_rustls() {
        let dir = std::env::temp_dir().join(format!("aktraen-phone-tls-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (cert, key) = load_or_create(&dir).unwrap();
        let (cert2, key2) = load_or_create(&dir).unwrap();
        assert_eq!((cert.clone(), key.clone()), (cert2, key2));
        acceptor_from(cert, key).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
