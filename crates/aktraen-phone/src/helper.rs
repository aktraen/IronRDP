//! The link to the Java helper (clipboard, text, rotation), over the abstract unix socket `@aktraen-phone`.
//!
//! Newline-delimited JSON. Helper → daemon: `hello {sdk, rotation}`, `clipboard {text}`, `rotation {rotation}`,
//! `pong {id}`. Daemon → helper: `text {text}`, `clipboard_set {text}`, `ping {id}`. A peer whose first line is
//! `probe` gets one self-test report line instead (`aktraen-phone selftest`, run as shell, asks the root
//! daemon).

use core::time::Duration;
use std::collections::HashMap;
use std::os::linux::net::SocketAddrExt as _;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

pub const SOCKET_NAME: &str = "aktraen-phone";
const SHELL_UID: u32 = 2000;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum FromHelper {
    Hello {
        sdk: u32,
        rotation: u8,
    },
    Clipboard {
        text: String,
    },
    Rotation {
        rotation: u8,
    },
    Pong {
        id: u64,
    },
    Probe,
    /// An `AKTPHONE` client message injected from the phone itself (`aktraen-phone send`), for checks.
    Send {
        message: crate::channel::ClientMessage,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ToHelper {
    Text { text: String },
    ClipboardSet { text: String },
    Ping { id: u64 },
}

/// What the daemon has set up so far.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Status {
    pub touch: bool,
    pub keys: bool,
    pub listening: bool,
}

/// Events the core receives from the helper.
#[derive(Debug)]
pub enum HelperEvent {
    Rotation(u8),
    Clipboard(String),
    Client(crate::channel::ClientMessage),
}

#[derive(Default)]
struct Inner {
    writer: Option<mpsc::UnboundedSender<String>>,
    pings: HashMap<u64, oneshot::Sender<()>>,
    next_ping: u64,
}

#[derive(Clone)]
pub struct HelperLink {
    inner: Arc<Mutex<Inner>>,
    status: Arc<Mutex<Status>>,
}

impl HelperLink {
    pub fn new(status: Arc<Mutex<Status>>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            status,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Sends a command to the helper; dropped (with a warning) when no helper is connected.
    pub fn send(&self, message: &ToHelper) {
        let Ok(line) = serde_json::to_string(message) else {
            return;
        };
        let sent = self.lock().writer.as_ref().is_some_and(|w| w.send(line).is_ok());
        if !sent {
            warn!("no helper connected: dropped a command");
        }
    }

    /// Whether the helper answers a ping within two seconds.
    pub async fn ping(&self) -> bool {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut inner = self.lock();
            inner.next_ping += 1;
            let id = inner.next_ping;
            inner.pings.insert(id, tx);
            id
        };
        self.send(&ToHelper::Ping { id });
        let ok = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .is_ok_and(|r| r.is_ok());
        self.lock().pings.remove(&id);
        ok
    }

    /// Accepts helper and probe connections for the life of the daemon.
    pub fn listen(&self, events: mpsc::UnboundedSender<HelperEvent>) -> anyhow::Result<()> {
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(SOCKET_NAME).context("socket name")?;
        let listener = std::os::unix::net::UnixListener::bind_addr(&addr).context("bind helper socket")?;
        listener.set_nonblocking(true).context("nonblocking")?;
        let listener = UnixListener::from_std(listener).context("helper socket")?;
        let link = self.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let uid = stream.peer_cred().map(|c| c.uid()).unwrap_or(u32::MAX);
                        if uid != 0 && uid != SHELL_UID {
                            warn!(uid, "refused a helper socket peer");
                            continue;
                        }
                        let link = link.clone();
                        let events = events.clone();
                        tokio::spawn(async move {
                            if let Err(error) = link.serve_peer(stream, events).await {
                                debug!(%error, "helper peer ended");
                            }
                        });
                    }
                    Err(error) => {
                        warn!(%error, "helper socket accept");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        });
        Ok(())
    }

    async fn serve_peer(&self, stream: UnixStream, events: mpsc::UnboundedSender<HelperEvent>) -> anyhow::Result<()> {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let first = lines.next_line().await?.context("peer closed")?;
        let first: FromHelper = serde_json::from_str(&first).context("bad first line")?;
        if first == FromHelper::Probe {
            let status = self
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let report = crate::selftest::collect(self, &status).await;
            let mut line = serde_json::to_string(&report)?;
            line.push('\n');
            write.write_all(line.as_bytes()).await?;
            return Ok(());
        }
        if let FromHelper::Send { message } = first {
            info!(?message, "local AKTPHONE message");
            let _ = events.send(HelperEvent::Client(message));
            write.write_all(b"{\"ok\":true}\n").await?;
            return Ok(());
        }
        let FromHelper::Hello { sdk, rotation } = first else {
            anyhow::bail!("helper did not say hello");
        };
        info!(sdk, rotation, "helper connected");
        let _ = events.send(HelperEvent::Rotation(rotation));
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        self.lock().writer = Some(tx.clone());
        let writer = tokio::spawn(async move {
            while let Some(mut line) = rx.recv().await {
                line.push('\n');
                if write.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let result = async {
            while let Some(line) = lines.next_line().await? {
                match serde_json::from_str::<FromHelper>(&line) {
                    Ok(FromHelper::Clipboard { text }) => {
                        let _ = events.send(HelperEvent::Clipboard(text));
                    }
                    Ok(FromHelper::Rotation { rotation }) => {
                        let _ = events.send(HelperEvent::Rotation(rotation));
                    }
                    Ok(FromHelper::Pong { id }) => {
                        if let Some(waiter) = self.lock().pings.remove(&id) {
                            let _ = waiter.send(());
                        }
                    }
                    Ok(other) => debug!(?other, "unexpected helper line"),
                    Err(error) => warn!(%error, "bad helper line"),
                }
            }
            anyhow::Ok(())
        }
        .await;
        {
            let mut inner = self.lock();
            if inner.writer.as_ref().is_some_and(|w| w.same_channel(&tx)) {
                inner.writer = None;
            }
        }
        writer.abort();
        info!("helper disconnected");
        result
    }
}

/// Hands one `AKTPHONE` client message to the running daemon, as if the browser had sent it.
pub async fn send(message: crate::channel::ClientMessage) -> anyhow::Result<()> {
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(SOCKET_NAME).context("socket name")?;
    let stream = std::os::unix::net::UnixStream::connect_addr(&addr).context("daemon not running")?;
    stream.set_nonblocking(true)?;
    let mut stream = UnixStream::from_std(stream)?;
    let mut line = serde_json::to_string(&FromHelper::Send { message })?;
    line.push('\n');
    stream.write_all(line.as_bytes()).await?;
    let (read, _write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .context("daemon did not answer")??
        .context("daemon closed")?;
    Ok(())
}

/// Asks the running daemon to run the self-test (`selftest`, as root or shell).
pub async fn probe() -> anyhow::Result<crate::selftest::Report> {
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(SOCKET_NAME).context("socket name")?;
    let stream = std::os::unix::net::UnixStream::connect_addr(&addr).context("daemon not running")?;
    stream.set_nonblocking(true)?;
    let mut stream = UnixStream::from_std(stream)?;
    stream.write_all(b"{\"t\":\"probe\"}\n").await?;
    let (read, _write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .context("daemon did not answer")??
        .context("daemon closed")?;
    serde_json::from_str(&line).context("bad status")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_lines() {
        let hello: FromHelper = serde_json::from_str(r#"{"t":"hello","sdk":33,"rotation":1}"#).unwrap();
        assert_eq!(hello, FromHelper::Hello { sdk: 33, rotation: 1 });
        assert_eq!(
            serde_json::to_string(&ToHelper::ClipboardSet { text: "a".to_owned() }).unwrap(),
            r#"{"t":"clipboard_set","text":"a"}"#
        );
    }
}
