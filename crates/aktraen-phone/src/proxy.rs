//! Auto proxy: every 3 s, ask `127.0.0.1:8080` (the desktop's proxy, reversed over adb) for a known CA.
//! On an answer, trust the CA and set the global HTTP proxy; after two misses, clear it.

use core::net::SocketAddr;
use core::time::Duration;

use anyhow::{Context as _, bail};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tracing::{info, warn};

use crate::channel::ProxyState;
use crate::config::ProxyMode;

pub const PROXY_ADDR: &str = "127.0.0.1:8080";
pub const PROBE_INTERVAL: Duration = Duration::from_secs(3);
const MISSES_BEFORE_CLEAR: u32 = 2;
const MAX_RESPONSE: usize = 256 * 1024;

/// The CA endpoints the known proxies answer through themselves: (kind, host, path).
pub const ENDPOINTS: [(&str, &str, &str); 3] = [
    ("burp", "burp", "/cert"),
    ("mitmproxy", "mitm.it", "/cert/pem"),
    ("zap", "zap", "/OTHER/core/other/rootcert/"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// Nothing listens.
    Miss,
    /// Something answers, but none of the known CA endpoints.
    Unknown,
    Found {
        kind: &'static str,
        der: Vec<u8>,
    },
}

/// Splits an HTTP/1.x response into status code and body.
pub fn parse_response(raw: &[u8]) -> anyhow::Result<(u16, &[u8])> {
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("no end of headers")?;
    let head = String::from_utf8_lossy(&raw[..head_end]);
    let status_line = head.lines().next().context("no status line")?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        bail!("not HTTP/1.x");
    }
    let code: u16 = parts.next().unwrap_or_default().parse().context("status code")?;
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        bail!("chunked responses are not supported");
    }
    Ok((code, &raw[head_end + 4..]))
}

async fn fetch(proxy: SocketAddr, host: &str, path: &str) -> std::io::Result<Vec<u8>> {
    let mut stream = TcpStream::connect(proxy).await?;
    let request =
        format!("GET http://{host}{path} HTTP/1.0\r\nHost: {host}\r\nAccept: */*\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 || out.len() > MAX_RESPONSE {
            break;
        }
        out.extend_from_slice(buf.get(..n).unwrap_or_default());
    }
    Ok(out)
}

/// Asks the proxy at `proxy` for each known CA endpoint.
pub async fn probe(proxy: SocketAddr) -> Probe {
    let mut answered = false;
    for (kind, host, path) in ENDPOINTS {
        let result = tokio::time::timeout(Duration::from_secs(2), fetch(proxy, host, path)).await;
        let raw = match result {
            Ok(Ok(raw)) => raw,
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => return Probe::Miss,
            Ok(Err(_)) | Err(_) => continue,
        };
        answered = true;
        let Ok((200, body)) = parse_response(&raw) else {
            continue;
        };
        if let Ok(der) = crate::trust::parse_certificate(body) {
            return Probe::Found { kind, der };
        }
    }
    if answered { Probe::Unknown } else { Probe::Miss }
}

/// The proxy state machine, fed one probe result at a time.
#[derive(Debug)]
pub struct ProxyTracker {
    mode: ProxyMode,
    misses: u32,
    /// Whether `http_proxy` is set: `None` until the first decision (a previous boot may have left it set).
    proxy_set: Option<bool>,
    trusted: Vec<Vec<u8>>,
    state: ProxyState,
}

/// What the loop must do after a probe.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Actions {
    pub trust: Option<Vec<u8>>,
    pub set_proxy: bool,
    pub clear_proxy: bool,
}

impl ProxyTracker {
    pub fn new(mode: ProxyMode) -> Self {
        Self {
            mode,
            misses: 0,
            proxy_set: None,
            trusted: Vec::new(),
            state: ProxyState {
                mode: mode.as_str().to_owned(),
                ..ProxyState::default()
            },
        }
    }

    pub fn state(&self) -> &ProxyState {
        &self.state
    }

    pub fn mode(&self) -> ProxyMode {
        self.mode
    }

    pub fn observe(&mut self, probe: Probe) -> Actions {
        let mut actions = Actions::default();
        match probe {
            Probe::Found { kind, der } => {
                self.misses = 0;
                if !self.trusted.contains(&der) {
                    actions.trust = Some(der.clone());
                    self.trusted.push(der);
                }
                if self.proxy_set != Some(true) {
                    actions.set_proxy = true;
                    self.proxy_set = Some(true);
                }
                self.state.linked = true;
                self.state.kind = Some(kind.to_owned());
                self.state.trusted = true;
            }
            Probe::Unknown => {
                self.misses = 0;
                self.state.linked = true;
                self.state.kind = None;
                self.state.trusted = false;
            }
            Probe::Miss => {
                self.misses = self.misses.saturating_add(1);
                if self.misses >= MISSES_BEFORE_CLEAR {
                    if self.proxy_set != Some(false) {
                        actions.clear_proxy = true;
                        self.proxy_set = Some(false);
                    }
                    self.state.linked = false;
                    self.state.kind = None;
                    self.state.trusted = false;
                }
            }
        }
        actions
    }

    /// The CA trust failed: report the proxy as found but not trusted, and try again next time.
    pub fn trust_failed(&mut self, der: &[u8]) {
        self.trusted.retain(|d| d != der);
        self.state.trusted = false;
    }
}

/// Carries out `actions`; returns false if trusting the CA failed.
pub async fn apply(actions: &Actions) -> bool {
    let mut ok = true;
    if let Some(der) = &actions.trust {
        match crate::trust::install_ca(der) {
            Ok(name) => info!(name, "proxy CA trusted"),
            Err(error) => {
                warn!(%error, "trust proxy CA");
                ok = false;
            }
        }
    }
    if actions.set_proxy {
        match crate::sys::settings_put("global", "http_proxy", PROXY_ADDR).await {
            Ok(()) => info!("http_proxy set"),
            Err(error) => warn!(%error, "set http_proxy"),
        }
    }
    if actions.clear_proxy {
        match crate::sys::settings_put("global", "http_proxy", ":0").await {
            Ok(()) => info!("http_proxy cleared"),
            Err(error) => warn!(%error, "clear http_proxy"),
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_responses() {
        let (code, body) = parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc").unwrap();
        assert_eq!((code, body), (200, &b"abc"[..]));
        assert_eq!(parse_response(b"HTTP/1.0 404 Not Found\r\n\r\n").unwrap().0, 404);
        assert!(parse_response(b"SSH-2.0-OpenSSH\r\n").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc").is_err());
    }

    #[test]
    fn tracker_sets_then_clears_after_two_misses() {
        let mut t = ProxyTracker::new(ProxyMode::Auto);
        let der = vec![1, 2, 3];
        let a = t.observe(Probe::Found {
            kind: "burp",
            der: der.clone(),
        });
        assert_eq!(a.trust, Some(der.clone()));
        assert!(a.set_proxy);
        assert!(t.state.linked && t.state.trusted);
        assert_eq!(t.state.kind.as_deref(), Some("burp"));
        assert_eq!(t.observe(Probe::Found { kind: "burp", der }), Actions::default());
        assert_eq!(t.observe(Probe::Miss), Actions::default());
        assert!(t.state.linked);
        let a = t.observe(Probe::Miss);
        assert!(a.clear_proxy);
        assert!(!t.state.linked && !t.state.trusted && t.state.kind.is_none());
        assert_eq!(t.observe(Probe::Miss), Actions::default());
    }

    #[test]
    fn tracker_clears_a_stale_proxy_once_at_start() {
        let mut t = ProxyTracker::new(ProxyMode::Auto);
        assert_eq!(t.observe(Probe::Miss), Actions::default());
        assert!(t.observe(Probe::Miss).clear_proxy);
        assert!(!t.observe(Probe::Miss).clear_proxy);
    }

    #[test]
    fn unknown_proxy_is_linked_but_not_trusted() {
        let mut t = ProxyTracker::new(ProxyMode::Auto);
        assert_eq!(t.observe(Probe::Unknown), Actions::default());
        assert!(t.state.linked);
        assert!(!t.state.trusted);
        assert_eq!(t.state.mode, "auto");
    }

    #[tokio::test]
    async fn probe_finds_a_ca_behind_a_local_proxy() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pem = include_str!("../tests/fixtures/ca2.pem");
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let reply = if req.starts_with("GET http://mitm.it/cert/pem ") {
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{pem}", pem.len())
                } else {
                    "HTTP/1.1 502 Bad Gateway\r\n\r\n".to_owned()
                };
                s.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let Probe::Found { kind, der } = probe(addr).await else {
            panic!("not found");
        };
        assert_eq!(kind, "mitmproxy");
        assert_eq!(der, crate::trust::parse_certificate(pem.as_bytes()).unwrap());

        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        assert_eq!(probe(closed_addr).await, Probe::Miss);
    }
}
