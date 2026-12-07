//! `aktraen-phone serve`: wait for boot, prepare the phone, then serve RDP on 3389.

use core::net::{Ipv4Addr, SocketAddr};
use core::time::Duration;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp_dvc::{DvcEncode, DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_pdu::rdp::capability_sets::{BitmapCodecs, Codec, CodecProperty, RemoteFxContainer};
use ironrdp_server::{DvcServerFactory, DvcServerHandle, RdpServer, ServerEvent, ServerEventSender};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Notify, mpsc};
use tracing::{info, warn};

use crate::apk::{self, ApkUpload};
use crate::capture::{FbDisplay, Framebuffer};
use crate::channel::{CHANNEL_NAME, ClientMessage, PhoneMessage, PhoneState};
use crate::config::{GuestConfig, ProxyMode};
use crate::helper::{HelperEvent, HelperLink, Status, ToHelper};
use crate::input::{InputCommand, InputDevices, InputHandler, TouchFactory};
use crate::proxy::{self, ProxyTracker};
use crate::uinput::Device;
use crate::{android, sys, tls};

pub const RDP_PORT: u16 = 3389;

/// Raw bytes sent as one `AKTPHONE` message.
struct Raw(Vec<u8>);

impl Encode for Raw {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "AktphoneMessage"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for Raw {}

/// Events for the core task.
enum CoreEvent {
    Client(ClientMessage, Vec<u8>),
    Connected,
    Disconnected,
    Helper(HelperEvent),
    Proxy(crate::channel::ProxyState),
    ApkInstalled(Result<String, String>),
}

struct PhoneDvc {
    core: mpsc::UnboundedSender<CoreEvent>,
    state: Arc<Mutex<PhoneState>>,
}

impl_as_any!(PhoneDvc);

impl DvcProcessor for PhoneDvc {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        let _ = self.core.send(CoreEvent::Connected);
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Ok(PhoneMessage::State(state)
            .encode()
            .map(|bytes| {
                let message: DvcMessage = Box::new(Raw(bytes));
                vec![message]
            })
            .unwrap_or_default())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        match ClientMessage::parse(payload) {
            Ok((message, body)) => {
                let _ = self.core.send(CoreEvent::Client(message, body.to_vec()));
            }
            Err(error) => warn!(%error, "bad AKTPHONE message"),
        }
        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        let _ = self.core.send(CoreEvent::Disconnected);
    }
}

impl DvcServerProcessor for PhoneDvc {}

struct PhoneDvcFactory {
    core: mpsc::UnboundedSender<CoreEvent>,
    state: Arc<Mutex<PhoneState>>,
}

impl ServerEventSender for PhoneDvcFactory {
    fn set_sender(&mut self, _sender: mpsc::UnboundedSender<ServerEvent>) {}
}

impl DvcServerFactory for PhoneDvcFactory {
    fn build_dvc_processor(&self) -> Box<dyn DvcServerProcessor> {
        Box::new(PhoneDvc {
            core: self.core.clone(),
            state: Arc::clone(&self.state),
        })
    }
}

fn remotefx_only() -> BitmapCodecs {
    BitmapCodecs(vec![
        Codec {
            id: 0,
            property: CodecProperty::RemoteFx(RemoteFxContainer::ServerContainer(1)),
        },
        Codec {
            id: 0,
            property: CodecProperty::ImageRemoteFx(RemoteFxContainer::ServerContainer(1)),
        },
    ])
}

struct Core {
    state: Arc<Mutex<PhoneState>>,
    channel: Option<DvcServerHandle>,
    connected: bool,
    helper: HelperLink,
    input: std::sync::mpsc::Sender<InputCommand>,
    upload: Option<ApkUpload>,
    last_progress: u64,
    clipboard: Option<String>,
    proxy_check: Arc<Notify>,
    events: mpsc::UnboundedSender<CoreEvent>,
}

impl Core {
    fn send(&self, message: &PhoneMessage) {
        if !self.connected {
            return;
        }
        let (Some(channel), Ok(bytes)) = (&self.channel, message.encode()) else {
            return;
        };
        if let Err(error) = channel.send(bytes) {
            warn!(%error, "AKTPHONE send");
        }
    }

    fn update_state(&self, change: impl FnOnce(&mut PhoneState)) {
        let state = {
            let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = state.clone();
            change(&mut state);
            (*state != before).then(|| state.clone())
        };
        if let Some(state) = state {
            self.send(&PhoneMessage::State(state));
        }
    }

    fn apk_result(&mut self, ok: bool, message: String) {
        if !ok {
            warn!(message, "APK");
        }
        self.send(&PhoneMessage::ApkResult { ok, message });
    }

    async fn handle(&mut self, event: CoreEvent) {
        match event {
            CoreEvent::Connected => {
                self.connected = true;
                info!("AKTPHONE open");
            }
            CoreEvent::Disconnected => {
                self.connected = false;
                if let Some(mut upload) = self.upload.take() {
                    upload.discard();
                }
            }
            CoreEvent::Helper(HelperEvent::Rotation(rotation)) => {
                info!(rotation, "rotation");
                self.update_state(|s| s.rotation = rotation);
            }
            CoreEvent::Helper(HelperEvent::Client(message)) => self.client(message, &[]).await,
            CoreEvent::Helper(HelperEvent::Clipboard(text)) => {
                if self.clipboard.as_deref() != Some(text.as_str()) {
                    info!(chars = text.chars().count(), "phone clipboard changed");
                    self.clipboard = Some(text.clone());
                    self.send(&PhoneMessage::Clipboard { text });
                }
            }
            CoreEvent::Proxy(proxy) => self.update_state(|s| s.proxy = proxy),
            CoreEvent::ApkInstalled(Ok(message)) => self.apk_result(true, message),
            CoreEvent::ApkInstalled(Err(message)) => self.apk_result(false, message),
            CoreEvent::Client(message, body) => self.client(message, &body).await,
        }
    }

    async fn client(&mut self, message: ClientMessage, body: &[u8]) {
        match message {
            ClientMessage::Key { name, action } => {
                let key = crate::keymap::named_key(name);
                let _ = self.input.send(InputCommand::Key { key, action });
            }
            ClientMessage::Rotate { rotation } => {
                let value = rotation.to_string();
                if let Err(error) = sys::settings_put("system", "user_rotation", &value).await {
                    warn!(%error, "rotate");
                }
            }
            ClientMessage::ClipboardSet { text, .. } => {
                let text = text.unwrap_or_default();
                self.clipboard = Some(text.clone());
                self.helper.send(&ToHelper::ClipboardSet { text });
            }
            ClientMessage::Text { text, .. } => self.helper.send(&ToHelper::Text {
                text: text.unwrap_or_default(),
            }),
            ClientMessage::ProxyCheck => {
                self.proxy_check.notify_one();
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                self.send(&PhoneMessage::State(state));
            }
            ClientMessage::ApkBegin { name, size, sha256 } => {
                if let Some(mut old) = self.upload.take() {
                    old.discard();
                }
                match ApkUpload::begin(Path::new(apk::UPLOAD_DIR), &name, size, &sha256) {
                    Ok(upload) => {
                        info!(name, size, "APK upload");
                        self.upload = Some(upload);
                        self.last_progress = 0;
                        self.send(&PhoneMessage::ApkProgress { received: 0, size });
                    }
                    Err(error) => self.apk_result(false, error.to_string()),
                }
            }
            ClientMessage::ApkChunk => {
                let Some(upload) = self.upload.as_mut() else {
                    self.apk_result(false, "no upload in progress".to_owned());
                    return;
                };
                match upload.chunk(body) {
                    Ok(received) => {
                        let size = upload.size();
                        if received == size || received - self.last_progress >= 1024 * 1024 {
                            self.last_progress = received;
                            self.send(&PhoneMessage::ApkProgress { received, size });
                        }
                    }
                    Err(error) => {
                        self.upload = None;
                        self.apk_result(false, error.to_string());
                    }
                }
            }
            ClientMessage::ApkEnd => {
                let Some(upload) = self.upload.take() else {
                    self.apk_result(false, "no upload in progress".to_owned());
                    return;
                };
                let name = upload.name().to_owned();
                match upload.finish() {
                    Ok(path) => {
                        let events = self.events.clone();
                        tokio::spawn(async move {
                            let result = apk::install(&path)
                                .await
                                .map(|_| format!("{name} installed"))
                                .map_err(|e| format!("{name}: {e}"));
                            let _ = events.send(CoreEvent::ApkInstalled(result));
                        });
                    }
                    Err(error) => self.apk_result(false, error.to_string()),
                }
            }
        }
    }
}

async fn proxy_loop(mode: ProxyMode, check: Arc<Notify>, events: mpsc::UnboundedSender<CoreEvent>) {
    let mut tracker = ProxyTracker::new(mode);
    let _ = events.send(CoreEvent::Proxy(tracker.state().clone()));
    if tracker.mode() == ProxyMode::Manual {
        return;
    }
    let addr: SocketAddr = proxy::PROXY_ADDR
        .parse()
        .unwrap_or_else(|_| SocketAddr::from((Ipv4Addr::LOCALHOST, 8080)));
    loop {
        let found = proxy::probe(addr).await;
        let trust = match &found {
            proxy::Probe::Found { der, .. } => Some(der.clone()),
            _ => None,
        };
        let actions = tracker.observe(found);
        if !proxy::apply(&actions).await
            && let Some(der) = trust
        {
            tracker.trust_failed(&der);
        }
        if events.send(CoreEvent::Proxy(tracker.state().clone())).is_err() {
            return;
        }
        let _ = tokio::time::timeout(proxy::PROBE_INTERVAL, check.notified()).await;
    }
}

async fn wait_for_boot() {
    loop {
        if sys::getprop("sys.boot_completed") == "1" {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn open_framebuffer() -> Framebuffer {
    loop {
        match Framebuffer::open() {
            Ok(fb) => return fb,
            Err(error) => {
                warn!(%error, "framebuffer not ready");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

pub async fn serve() -> anyhow::Result<()> {
    std::fs::create_dir_all(android::DATA_DIR).context("create /data/aktraen")?;
    let config = GuestConfig::load_saved();
    info!(?config, "serve: waiting for boot");
    wait_for_boot().await;
    let (release, sdk) = android::version();
    info!(release, sdk, "booted");
    if let Some(hostname) = &config.hostname {
        android::apply_hostname(hostname).await;
    }
    android::first_boot(sdk).await;
    let acceptor = tls::acceptor(Path::new(android::DATA_DIR))?;
    let fb = open_framebuffer();
    let geometry = fb.geometry();
    drop(fb);
    info!(?geometry, "framebuffer");

    let status = Arc::new(Mutex::new(Status::default()));
    let devices = InputDevices {
        touch: Device::touchscreen(geometry.width, geometry.height)?,
        keys: Device::keyboard()?,
    };
    {
        let mut status = status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        status.touch = true;
        status.keys = true;
    }
    let input = crate::input::spawn(devices, geometry.width, geometry.height)?;

    let (core_tx, mut core_rx) = mpsc::unbounded_channel::<CoreEvent>();
    let helper = HelperLink::new(Arc::clone(&status));
    let (helper_tx, mut helper_rx) = mpsc::unbounded_channel::<HelperEvent>();
    helper.listen(helper_tx)?;
    {
        let core_tx = core_tx.clone();
        tokio::spawn(async move {
            while let Some(event) = helper_rx.recv().await {
                let _ = core_tx.send(CoreEvent::Helper(event));
            }
        });
    }

    let state = Arc::new(Mutex::new(PhoneState {
        booted: true,
        rotation: 0,
        release,
        sdk,
        proxy: crate::channel::ProxyState {
            mode: config.proxy.as_str().to_owned(),
            ..Default::default()
        },
    }));
    let proxy_check = Arc::new(Notify::new());
    tokio::spawn(proxy_loop(config.proxy, Arc::clone(&proxy_check), core_tx.clone()));

    let mut server = RdpServer::builder()
        .with_addr(SocketAddr::from((Ipv4Addr::UNSPECIFIED, RDP_PORT)))
        .with_tls(acceptor)
        .with_input_handler(InputHandler {
            input: input.clone(),
            helper: helper.clone(),
            high_surrogate: None,
        })
        .with_display_handler(FbDisplay { geometry })
        .with_bitmap_codecs(remotefx_only())
        .with_rdpei_factory(Some(Box::new(TouchFactory { input: input.clone() })))
        .with_dvc_factory(Box::new(PhoneDvcFactory {
            core: core_tx.clone(),
            state: Arc::clone(&state),
        }))
        .build();

    let mut core = Core {
        state,
        channel: Some(server.dvc_handle(CHANNEL_NAME)),
        connected: false,
        helper,
        input: input.clone(),
        upload: None,
        last_progress: 0,
        clipboard: None,
        proxy_check,
        events: core_tx.clone(),
    };
    tokio::spawn(async move {
        while let Some(event) = core_rx.recv().await {
            core.handle(event).await;
        }
    });

    let listener = listen().context("listen on 3389")?;
    status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .listening = true;
    info!(port = RDP_PORT, "phone ready: serving RDP");
    serve_sessions(&mut server, listener, &input, &core_tx).await
}

fn listen() -> anyhow::Result<TcpListener> {
    let socket = TcpSocket::new_v4().context("socket")?;
    socket.set_reuseaddr(true).context("SO_REUSEADDR")?;
    socket
        .bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, RDP_PORT)))
        .context("bind")?;
    socket.listen(16).context("listen")
}

/// TCP keepalive: a peer that vanished without a FIN is dropped after about a minute.
fn set_keepalive(stream: &TcpStream) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;

    let fd = stream.as_raw_fd();
    let options: [(libc::c_int, libc::c_int, libc::c_int); 4] = [
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
        (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 30),
        (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 10),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3),
    ];
    for (level, name, value) in options {
        // SAFETY: `fd` is an open socket owned by `stream`; `value` lives across the call and its size is passed.
        let ret = unsafe {
            libc::setsockopt(
                fd,
                level,
                name,
                core::ptr::from_ref(&value).cast::<libc::c_void>(),
                libc::socklen_t::try_from(size_of::<libc::c_int>()).unwrap_or(4),
            )
        };
        if ret != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// One RDP session at a time, newest wins: a new connection ends the current one.
async fn serve_sessions(
    server: &mut RdpServer,
    listener: TcpListener,
    input: &std::sync::mpsc::Sender<InputCommand>,
    core: &mpsc::UnboundedSender<CoreEvent>,
) -> anyhow::Result<()> {
    let (conn_tx, mut conn_rx) = mpsc::unbounded_channel::<(TcpStream, SocketAddr)>();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    if let Err(error) = stream.set_nodelay(true) {
                        warn!(%peer, %error, "TCP_NODELAY");
                    }
                    if let Err(error) = set_keepalive(&stream) {
                        warn!(%peer, %error, "TCP keepalive");
                    }
                    if conn_tx.send((stream, peer)).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    warn!(%error, "accept");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    });
    let mut next = conn_rx.recv().await;
    while let Some((stream, peer)) = next.take() {
        info!(%peer, "RDP session");
        let newer = tokio::select! {
            result = server.run_connection(stream) => {
                match result {
                    Ok(()) => info!(%peer, "RDP session ended"),
                    Err(error) => warn!(%peer, ?error, "RDP session failed"),
                }
                None
            }
            Some(newer) = conn_rx.recv() => {
                info!(%peer, newer = %newer.1, "a newer RDP connection replaces the session");
                Some(newer)
            }
        };
        let _ = input.send(InputCommand::ReleaseAll);
        let _ = core.send(CoreEvent::Disconnected);
        next = match newer {
            Some(newer) => Some(newer),
            None => conn_rx.recv().await,
        };
    }
    anyhow::bail!("the RDP listener stopped")
}
