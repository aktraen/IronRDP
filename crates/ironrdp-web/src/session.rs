use core::cell::{Cell, RefCell};
use core::net::{Ipv4Addr, SocketAddrV4};
use core::num::NonZeroU32;
use core::time::Duration;
use std::borrow::Cow;
use std::rc::Rc;

use anyhow::Context as _;
use base64::Engine as _;
use futures_channel::mpsc;
use futures_util::io::{ReadHalf, WriteHalf};
use futures_util::{AsyncWriteExt as _, FutureExt as _, StreamExt as _, select};
use gloo_net::websocket;
use gloo_net::websocket::futures::WebSocket;
use gloo_timers::future::IntervalStream;
use iron_remote_desktop::{CursorStyle, DesktopSize, Extension, IronErrorKind};
use ironrdp::cliprdr::CliprdrClient;
use ironrdp::cliprdr::backend::ClipboardMessage;
use ironrdp::cliprdr::pdu::{FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor};
use ironrdp::connector::connection_activation::ConnectionActivationState;
use ironrdp::connector::credssp::KerberosConfig;
use ironrdp::connector::{self, ClientConnector, Credentials};
use ironrdp::displaycontrol::client::DisplayControlClient;
use ironrdp::dvc::DrdynvcClient;
use ironrdp::graphics::image_processing::PixelFormat;
use ironrdp::pdu::input::fast_path::FastPathInputEvent;
use ironrdp::pdu::rdp::capability_sets::{BitmapCodecs, client_codecs_capabilities};
use ironrdp::pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp::rdpdr::Rdpdr;
use ironrdp::rdpdr::pdu::efs::{DEFAULT_PRINTER_DRIVER_NAME, MICROSOFT_PRINT_TO_PDF_DRIVER_NAME};
use ironrdp::rdpei::RdpeiClient;
use ironrdp::rdpsnd::client::{NoopRdpsndBackend, Rdpsnd};
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{
    ActiveStage, ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason, WindowOrderErrorPolicy,
};
use ironrdp_core::WriteBuf;
use ironrdp_futures::bytes::BytesMut;
use ironrdp_futures::{FramedWrite, LocalFuturesFramed, single_sequence_step_read};
use ironrdp_pdu::PduResult;
use ironrdp_rail::client::{RailClient, RailSvcMessages};
use ironrdp_svc::SvcMessage;
use rgb::AsPixels as _;
use tap::prelude::*;
use tracing::{debug, error, info, trace, warn};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast as _, JsValue};
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlCanvasElement;

// aktraen: defer a JS callback to a microtask so it runs AFTER the current executor poll
// releases its borrow. Calling set_cursor_style's JS callback synchronously inside the run()
// Task's poll re-enters the single-threaded futures executor during a drag (rapid cursor
// updates) -> "RefCell already borrowed" abort. queueMicrotask bypasses the executor entirely.
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = queueMicrotask)]
    pub(crate) fn queue_microtask(cb: &js_sys::Function);
}

use crate::canvas::Canvas;
use crate::clipboard;
use crate::clipboard::{ClipboardData, FileMetadata, WasmClipboard, WasmClipboardBackend, WasmClipboardBackendMessage};
use crate::error::IronError;
use crate::image::extract_partial_image;
use crate::input::InputTransaction;
use crate::network_client::WasmNetworkClient;
use crate::phone::js::JsPhoneSink;
use crate::phone::{
    PhoneChannelClient, PhoneShared, TouchInput, WebPhone, admit_send, admit_touch, encode_phone_message,
};
use crate::printer::{JsPrinterStreamCallbacks, WasmPrinter, WasmPrinterBackend, wasm_printer_pair};
use crate::rail::js::JsRailSink;
use crate::rail::{DamageBatch, RailOp, RailShared, RemoteAppConfig, WebRail, admit_op};

const DEFAULT_WIDTH: u16 = 1280;
const DEFAULT_HEIGHT: u16 = 720;

#[derive(Clone, Default)]
pub(crate) struct SessionBuilder(Rc<RefCell<SessionBuilderInner>>);

struct SessionBuilderInner {
    username: Option<String>,
    destination: Option<String>,
    server_domain: Option<String>,
    password: Option<String>,
    proxy_address: Option<String>,
    auth_token: Option<String>,
    pcb: Option<String>,
    vmconnect: Option<String>,
    kdc_proxy_url: Option<String>,
    client_name: String,
    desktop_size: DesktopSize,

    render_canvas: Option<HtmlCanvasElement>,
    set_cursor_style_callback: Option<js_sys::Function>,
    set_cursor_style_callback_context: Option<JsValue>,
    remote_clipboard_changed_callback: Option<js_sys::Function>,
    force_clipboard_update_callback: Option<js_sys::Function>,
    // File transfer callbacks
    files_available_callback: Option<js_sys::Function>,
    file_contents_request_callback: Option<js_sys::Function>,
    file_contents_response_callback: Option<js_sys::Function>,
    lock_callback: Option<js_sys::Function>,
    unlock_callback: Option<js_sys::Function>,
    locks_expired_callback: Option<js_sys::Function>,
    format_list_response_callback: Option<js_sys::Function>,

    // Setting printer stream callbacks activates the virtual printer.
    invalid_print_job_stream_callbacks: bool,
    print_job_stream_callbacks: Option<JsPrinterStreamCallbacks>,
    printer_name: Option<String>,
    printer_device_id: Option<u32>,
    printer_driver_name: Option<String>,

    use_display_control: bool,
    enable_credssp: bool,
    legacy_graphics: bool,
    outbound_message_size_limit: Option<usize>,
    canvas_resized_callback: Option<js_sys::Function>,

    // RemoteApp (RAIL): set through extension(), off unless `remote_app` is given.
    remote_app: Option<RemoteAppConfig>,
    invalid_remote_app: Option<String>,
    rail_window_callback: Option<js_sys::Function>,
    rail_state_callback: Option<js_sys::Function>,
    graphics_region_callback: Option<js_sys::Function>,

    // Phone (RDPEI touch + AKTPHONE): set through extension(), off unless `phone` is true.
    phone: bool,
    phone_message_callback: Option<js_sys::Function>,
}

impl Default for SessionBuilderInner {
    fn default() -> Self {
        Self {
            username: None,
            destination: None,
            server_domain: None,
            password: None,
            proxy_address: None,
            auth_token: None,
            pcb: None,
            vmconnect: None,
            kdc_proxy_url: None,
            client_name: "ironrdp-web".to_owned(),
            desktop_size: DesktopSize {
                width: DEFAULT_WIDTH,
                height: DEFAULT_HEIGHT,
            },

            render_canvas: None,
            set_cursor_style_callback: None,
            set_cursor_style_callback_context: None,
            remote_clipboard_changed_callback: None,
            force_clipboard_update_callback: None,
            files_available_callback: None,
            file_contents_request_callback: None,
            file_contents_response_callback: None,
            lock_callback: None,
            unlock_callback: None,
            locks_expired_callback: None,
            format_list_response_callback: None,

            invalid_print_job_stream_callbacks: false,
            print_job_stream_callbacks: None,
            printer_name: None,
            printer_device_id: None,
            printer_driver_name: None,

            use_display_control: false,
            enable_credssp: true,
            legacy_graphics: false,
            outbound_message_size_limit: None,
            canvas_resized_callback: None,

            remote_app: None,
            invalid_remote_app: None,
            rail_window_callback: None,
            rail_state_callback: None,
            graphics_region_callback: None,

            phone: false,
            phone_message_callback: None,
        }
    }
}

impl iron_remote_desktop::SessionBuilder for SessionBuilder {
    type Session = Session;
    type Error = IronError;

    fn create() -> Self {
        Self(Rc::new(RefCell::new(SessionBuilderInner::default())))
    }

    /// Required
    fn username(&self, username: String) -> Self {
        self.0.borrow_mut().username = Some(username);
        self.clone()
    }

    /// Required
    fn destination(&self, destination: String) -> Self {
        self.0.borrow_mut().destination = Some(destination);
        self.clone()
    }

    /// Optional
    fn server_domain(&self, server_domain: String) -> Self {
        self.0.borrow_mut().server_domain = if server_domain.is_empty() {
            None
        } else {
            Some(server_domain)
        };
        self.clone()
    }

    /// Required
    fn password(&self, password: String) -> Self {
        self.0.borrow_mut().password = Some(password);
        self.clone()
    }

    /// Required
    fn proxy_address(&self, address: String) -> Self {
        self.0.borrow_mut().proxy_address = Some(address);
        self.clone()
    }

    /// Required
    fn auth_token(&self, token: String) -> Self {
        self.0.borrow_mut().auth_token = Some(token);
        self.clone()
    }

    /// Optional
    fn desktop_size(&self, desktop_size: DesktopSize) -> Self {
        self.0.borrow_mut().desktop_size = desktop_size;
        self.clone()
    }

    /// Optional
    fn render_canvas(&self, canvas: HtmlCanvasElement) -> Self {
        self.0.borrow_mut().render_canvas = Some(canvas);
        self.clone()
    }

    /// Required.
    ///
    /// # Callback signature:
    /// ```typescript
    /// function callback(
    ///     cursor_kind: string,
    ///     cursor_data: string | undefined,
    ///     hotspot_x: number | undefined,
    ///     hotspot_y: number | undefined
    /// ): void
    /// ```
    ///
    /// # Cursor kinds:
    /// - `default` (default system cursor); other arguments are `UNDEFINED`
    /// - `none` (hide cursor); other arguments are `UNDEFINED`
    /// - `url` (custom cursor data URL); `cursor_data` contains the data URL with Base64-encoded
    ///   cursor bitmap; `hotspot_x` and `hotspot_y` are set to the cursor hotspot coordinates.
    fn set_cursor_style_callback(&self, callback: js_sys::Function) -> Self {
        self.0.borrow_mut().set_cursor_style_callback = Some(callback);
        self.clone()
    }

    /// Required.
    fn set_cursor_style_callback_context(&self, context: JsValue) -> Self {
        self.0.borrow_mut().set_cursor_style_callback_context = Some(context);
        self.clone()
    }

    /// Optional
    fn remote_clipboard_changed_callback(&self, callback: js_sys::Function) -> Self {
        self.0.borrow_mut().remote_clipboard_changed_callback = Some(callback);
        self.clone()
    }

    /// Optional
    fn force_clipboard_update_callback(&self, callback: js_sys::Function) -> Self {
        self.0.borrow_mut().force_clipboard_update_callback = Some(callback);
        self.clone()
    }

    /// Called after a Deactivation-Reactivation Sequence resizes the canvas to the server's desktop size.
    fn canvas_resized_callback(&self, callback: js_sys::Function) -> Self {
        self.0.borrow_mut().canvas_resized_callback = Some(callback);
        self.clone()
    }

    fn extension(&self, ext: Extension) -> Self {
        iron_remote_desktop::extension_match! {
            match ext;
            |pcb: String| { self.0.borrow_mut().pcb = Some(pcb) };
            |vmconnect: String| { self.0.borrow_mut().vmconnect = Some(vmconnect) };
            |kdc_proxy_url: String| { self.0.borrow_mut().kdc_proxy_url = Some(kdc_proxy_url) };
            |display_control: bool| { self.0.borrow_mut().use_display_control = display_control };
            |enable_credssp: bool| { self.0.borrow_mut().enable_credssp = enable_credssp };
            |legacy_graphics: bool| { self.0.borrow_mut().legacy_graphics = legacy_graphics };
            |outbound_message_size_limit: f64| {
                let limit = if outbound_message_size_limit >= 0.0 && outbound_message_size_limit <= f64::from(u32::MAX) {
                    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    { outbound_message_size_limit as usize }
                } else {
                    warn!(outbound_message_size_limit, "Invalid outbound message size limit; fallback to unlimited");
                    0 // Fallback to no limit for invalid values.
                };
                self.0.borrow_mut().outbound_message_size_limit = if limit > 0 { Some(limit) } else { None };
            };
            // File transfer callbacks - protocol-specific, routed through extension()
            // rather than dedicated trait methods to keep iron-remote-desktop protocol-agnostic.
            |files_available_callback: JsValue| {
                self.0.borrow_mut().files_available_callback = files_available_callback.dyn_into::<js_sys::Function>().ok();
            };
            |file_contents_request_callback: JsValue| {
                self.0.borrow_mut().file_contents_request_callback = file_contents_request_callback.dyn_into::<js_sys::Function>().ok();
            };
            |file_contents_response_callback: JsValue| {
                self.0.borrow_mut().file_contents_response_callback = file_contents_response_callback.dyn_into::<js_sys::Function>().ok();
            };
            |lock_callback: JsValue| {
                self.0.borrow_mut().lock_callback = lock_callback.dyn_into::<js_sys::Function>().ok();
            };
            |unlock_callback: JsValue| {
                self.0.borrow_mut().unlock_callback = unlock_callback.dyn_into::<js_sys::Function>().ok();
            };
            |locks_expired_callback: JsValue| {
                self.0.borrow_mut().locks_expired_callback = locks_expired_callback.dyn_into::<js_sys::Function>().ok();
            };
            |format_list_response_callback: JsValue| {
                self.0.borrow_mut().format_list_response_callback = format_list_response_callback.dyn_into::<js_sys::Function>().ok();
            };
            |print_job_stream_callbacks: JsValue| {
                let mut inner = self.0.borrow_mut();
                match parse_print_job_stream_callbacks(print_job_stream_callbacks) {
                    Ok(callbacks) => {
                        inner.invalid_print_job_stream_callbacks = false;
                        inner.print_job_stream_callbacks = Some(callbacks);
                    }
                    Err(error) => {
                        inner.invalid_print_job_stream_callbacks = true;
                        inner.print_job_stream_callbacks = None;
                        warn!(%error, "Invalid print_job_stream_callbacks; printer streaming requires onJobData and onJobComplete functions");
                    }
                }
            };
            |printer_name: String| {
                let mut inner = self.0.borrow_mut();
                inner.printer_name = if printer_name.is_empty() { None } else { Some(printer_name) };
            };
            |printer_device_id: f64| {
                let id = if printer_device_id >= 0.0 && printer_device_id <= f64::from(u32::MAX) {
                    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    { printer_device_id as u32 }
                } else {
                    warn!(printer_device_id, "Invalid printer_device_id; falling back to default");
                    0
                };
                let mut inner = self.0.borrow_mut();
                inner.printer_device_id = if id > 0 { Some(id) } else { None };
            };
            |printer_driver_name: String| {
                let mut inner = self.0.borrow_mut();
                inner.printer_driver_name = if printer_driver_name.is_empty() {
                    None
                } else {
                    Some(printer_driver_name)
                };
            };
            |remote_app: JsValue| {
                let mut inner = self.0.borrow_mut();
                match parse_remote_app(remote_app) {
                    Ok(config) => {
                        inner.remote_app = Some(config);
                        inner.invalid_remote_app = None;
                    }
                    Err(error) => {
                        warn!(%error, "Invalid remote_app");
                        inner.remote_app = None;
                        inner.invalid_remote_app = Some(format!("{error:#}"));
                    }
                }
            };
            |rail_window_callback: JsValue| {
                self.0.borrow_mut().rail_window_callback = rail_window_callback.dyn_into::<js_sys::Function>().ok();
            };
            |rail_state_callback: JsValue| {
                self.0.borrow_mut().rail_state_callback = rail_state_callback.dyn_into::<js_sys::Function>().ok();
            };
            |graphics_region_callback: JsValue| {
                self.0.borrow_mut().graphics_region_callback = graphics_region_callback.dyn_into::<js_sys::Function>().ok();
            };
            |phone: bool| { self.0.borrow_mut().phone = phone };
            |phone_message_callback: JsValue| {
                self.0.borrow_mut().phone_message_callback = phone_message_callback.dyn_into::<js_sys::Function>().ok();
            };
        }

        self.clone()
    }

    async fn connect(&self) -> Result<Self::Session, Self::Error> {
        let (
            username,
            destination,
            server_domain,
            password,
            proxy_address,
            auth_token,
            pcb,
            vmconnect,
            kdc_proxy_url,
            client_name,
            desktop_size,
            render_canvas,
            set_cursor_style_callback,
            set_cursor_style_callback_context,
            remote_clipboard_changed_callback,
            force_clipboard_update_callback,
            files_available_callback,
            file_contents_request_callback,
            file_contents_response_callback,
            lock_callback,
            unlock_callback,
            locks_expired_callback,
            format_list_response_callback,
            invalid_print_job_stream_callbacks,
            print_job_stream_callbacks,
            printer_name,
            printer_device_id,
            printer_driver_name,
            outbound_message_size_limit,
            legacy_graphics,
            canvas_resized_callback,
        );

        {
            let inner = self.0.borrow();

            username = inner.username.clone().context("username missing")?;
            destination = inner.destination.clone().context("destination missing")?;
            server_domain = inner.server_domain.clone();
            password = inner.password.clone().context("password missing")?;
            proxy_address = inner.proxy_address.clone().context("proxy_address missing")?;
            auth_token = inner.auth_token.clone().context("auth_token missing")?;
            pcb = inner.pcb.clone();
            vmconnect = inner.vmconnect.clone();
            kdc_proxy_url = inner.kdc_proxy_url.clone();
            client_name = inner.client_name.clone();
            desktop_size = inner.desktop_size;

            render_canvas = inner.render_canvas.clone().context("render_canvas missing")?;

            set_cursor_style_callback = inner
                .set_cursor_style_callback
                .clone()
                .context("set_cursor_style_callback missing")?;
            set_cursor_style_callback_context = inner
                .set_cursor_style_callback_context
                .clone()
                .context("set_cursor_style_callback_context missing")?;
            remote_clipboard_changed_callback = inner.remote_clipboard_changed_callback.clone();
            force_clipboard_update_callback = inner.force_clipboard_update_callback.clone();
            files_available_callback = inner.files_available_callback.clone();
            file_contents_request_callback = inner.file_contents_request_callback.clone();
            file_contents_response_callback = inner.file_contents_response_callback.clone();
            lock_callback = inner.lock_callback.clone();
            unlock_callback = inner.unlock_callback.clone();
            locks_expired_callback = inner.locks_expired_callback.clone();
            format_list_response_callback = inner.format_list_response_callback.clone();
            invalid_print_job_stream_callbacks = inner.invalid_print_job_stream_callbacks;
            print_job_stream_callbacks = inner.print_job_stream_callbacks.clone();
            printer_name = inner.printer_name.clone();
            printer_device_id = inner.printer_device_id;
            printer_driver_name = inner.printer_driver_name.clone();
            outbound_message_size_limit = inner.outbound_message_size_limit;
            legacy_graphics = inner.legacy_graphics;
            canvas_resized_callback = inner.canvas_resized_callback.clone();
        }

        if pcb.is_some() && vmconnect.is_some() {
            return Err(anyhow::Error::msg("generic preconnection blob and VMConnect are mutually exclusive").into());
        }

        let (remote_app, rail_window_callback, rail_state_callback, graphics_region_callback) = {
            let inner = self.0.borrow();
            if let Some(error) = &inner.invalid_remote_app {
                return Err(IronError::from(anyhow::anyhow!("invalid remote_app: {error}")));
            }
            (
                inner.remote_app.clone(),
                inner.rail_window_callback.clone(),
                inner.rail_state_callback.clone(),
                inner.graphics_region_callback.clone(),
            )
        };
        let (phone, phone_message_callback) = {
            let inner = self.0.borrow();
            (inner.phone, inner.phone_message_callback.clone())
        };

        info!("Connect to RDP host");

        let mut config = build_config(
            username,
            password,
            server_domain,
            client_name.clone(),
            desktop_size,
            legacy_graphics,
            remote_app.as_ref(),
        );
        let rail_client = remote_app
            .as_ref()
            .map(|app| app.rail_client(desktop_size.width, desktop_size.height));

        let enable_credssp = self.0.borrow().enable_credssp;
        config.enable_credssp = enable_credssp;

        let (input_events_tx, input_events_rx) = mpsc::unbounded();

        let clipboard = remote_clipboard_changed_callback.clone().map(|callback| {
            WasmClipboard::new(
                clipboard::WasmClipboardMessageProxy::new(input_events_tx.clone()),
                clipboard::JsClipboardCallbacks {
                    on_remote_clipboard_changed: callback,
                    on_force_clipboard_update: force_clipboard_update_callback,
                    on_files_available: files_available_callback,
                    on_file_contents_request: file_contents_request_callback,
                    on_file_contents_response: file_contents_response_callback,
                    on_lock: lock_callback,
                    on_unlock: unlock_callback,
                    on_locks_expired: locks_expired_callback,
                    on_format_list_response: format_list_response_callback,
                },
            )
        });

        if invalid_print_job_stream_callbacks {
            return Err(IronError::from(anyhow::anyhow!(
                "printer redirection requires valid print_job_stream_callbacks"
            )));
        }

        // Build the virtual-printer pair when JS printer callbacks were
        // registered via extension(). Backend is Send (holds the mpsc proxy
        // only) and goes into the SVC processor below; the front-end
        // `WasmPrinter` owns the JS callbacks and lives on `Session`.
        let (printer_backend, printer) = match print_job_stream_callbacks {
            Some(callbacks) => {
                let (backend, printer) = wasm_printer_pair(input_events_tx.clone(), callbacks);
                (Some(backend), Some(printer))
            }
            None => (None, None),
        };

        // Default to 2 to avoid a potential collision if drive redirection is
        // enabled in the same session.
        let printer_device_id = printer_device_id.unwrap_or(2);
        let printer_name = printer_name.unwrap_or_else(|| "IronRDP Virtual Printer".to_owned());
        let printer_driver_name = printer_driver_name.unwrap_or_else(default_printer_driver_name);

        let ws = WebSocket::open(&proxy_address).context("couldn't open WebSocket")?;

        // NOTE: ideally, when the WebSocket can't be opened, the above call should fail with details on why is that
        // (e.g., the proxy hostname could not be resolved, proxy service is not running), but errors are neved
        // bubbled up in practice, so instead we poll the WebSocket state until we know its connected (i.e., the
        // WebSocket handshake is a success and user data can be exchanged).
        loop {
            match ws.state() {
                websocket::State::Closing | websocket::State::Closed => {
                    return Err(IronError::from(anyhow::anyhow!(
                        "failed to connect to {proxy_address} (WebSocket is `{:?}`)",
                        ws.state()
                    ))
                    .with_kind(IronErrorKind::ProxyConnect));
                }
                websocket::State::Connecting => {
                    trace!("WebSocket is connecting to proxy at {proxy_address}...");
                    gloo_timers::future::sleep(Duration::from_millis(50)).await;
                }
                websocket::State::Open => {
                    debug!("WebSocket connected to {proxy_address} with success");
                    break;
                }
            }
        }

        let use_display_control = self.0.borrow().use_display_control;

        let (connection_result, framed) = connect(ConnectParams {
            ws,
            config,
            proxy_auth_token: auth_token,
            destination,
            pcb,
            vmconnect,
            kdc_proxy_url,
            clipboard_backend: clipboard.as_ref().map(|clip| clip.backend()),
            printer_backend,
            printer_device_id,
            printer_name,
            printer_driver_name,
            computer_name: client_name.clone(),
            use_display_control,
            rail_client,
            phone,
        })
        .await?;

        info!("Connected!");

        let (rdp_reader, rdp_writer) = split_connected(framed);

        let (writer_tx, writer_rx) = mpsc::unbounded();

        spawn_local(writer_task(writer_rx, rdp_writer, outbound_message_size_limit));

        let rail_shared = remote_app
            .as_ref()
            .map(|_| Rc::new(RefCell::new(RailShared::default())));
        let rail = remote_app.zip(rail_shared.clone()).map(|(config, shared)| RailParts {
            config,
            sink: JsRailSink {
                window_callback: rail_window_callback,
                state_callback: rail_state_callback,
            },
            shared,
        });

        let phone_shared = phone.then(|| Rc::new(RefCell::new(PhoneShared::default())));
        let web_phone = phone_shared.clone().map(|shared| {
            WebPhone::new(
                JsPhoneSink {
                    callback: phone_message_callback,
                },
                shared,
            )
        });

        Ok(Session {
            desktop_size: connection_result.desktop_size,
            input_database: RefCell::new(ironrdp::input::Database::new()),
            writer_tx,
            input_events_tx,

            render_canvas,
            set_cursor_style_callback,
            set_cursor_style_callback_context,

            input_events_rx: RefCell::new(Some(input_events_rx)),
            rdp_reader: RefCell::new(Some(rdp_reader)),
            connection_result: RefCell::new(Some(connection_result)),
            clipboard: RefCell::new(Some(clipboard)),
            printer: RefCell::new(Some(printer)),
            display_control_ready: Cell::new(false),
            canvas_resized_callback,
            rail: RefCell::new(rail),
            rail_shared,
            graphics_region_callback,
            phone: RefCell::new(web_phone),
            phone_shared,
        })
    }
}

pub(crate) type FastPathInputEvents = smallvec::SmallVec<[FastPathInputEvent; 2]>;

#[derive(Debug)]
pub(crate) enum RdpInputEvent {
    Cliprdr(ClipboardMessage),
    ClipboardBackend(WasmClipboardBackendMessage),
    /// Printer backend → event loop: a print job finished and its bytes are
    /// ready for delivery to JS. See [`crate::printer::PrinterBackendMessage`].
    Printer(crate::printer::PrinterBackendMessage),
    FastPath(FastPathInputEvents),
    Resize {
        width: u32,
        height: u32,
        scale_factor: Option<u32>,
        physical_size: Option<(u32, u32)>,
    },
    /// A RemoteApp operation from `invoke_extension`.
    Rail(RailOp),
    /// A touch frame from `invoke_extension`, sent over RDPEI.
    Touch(ironrdp::rdpei::pdu::TouchEventPdu),
    /// An `AKTPHONE` message from `invoke_extension`.
    Phone(Vec<u8>),
    TerminateSession,
}

pub(crate) struct SessionTerminationInfo {
    reason: GracefulDisconnectReason,
}

impl iron_remote_desktop::SessionTerminationInfo for SessionTerminationInfo {
    fn reason(&self) -> String {
        self.reason.to_string()
    }
}

pub(crate) struct Session {
    desktop_size: connector::DesktopSize,
    input_database: RefCell<ironrdp::input::Database>,
    writer_tx: mpsc::UnboundedSender<Vec<u8>>,
    input_events_tx: mpsc::UnboundedSender<RdpInputEvent>,

    render_canvas: HtmlCanvasElement,
    set_cursor_style_callback: js_sys::Function,
    set_cursor_style_callback_context: JsValue,

    // Consumed when `run` is called
    input_events_rx: RefCell<Option<mpsc::UnboundedReceiver<RdpInputEvent>>>,
    connection_result: RefCell<Option<connector::ConnectionResult>>,
    rdp_reader: RefCell<Option<SessionReader<WebSocket>>>,
    clipboard: RefCell<Option<Option<WasmClipboard>>>,
    printer: RefCell<Option<Option<WasmPrinter>>>,

    display_control_ready: Cell<bool>,
    canvas_resized_callback: Option<js_sys::Function>,

    // RemoteApp: `rail` is consumed when `run` is called; `rail_shared` stays readable by `rail_state`.
    rail: RefCell<Option<RailParts>>,
    rail_shared: Option<Rc<RefCell<RailShared>>>,
    graphics_region_callback: Option<js_sys::Function>,

    // Phone: `phone` is consumed when `run` is called; `phone_shared` gates the phone operations.
    phone: RefCell<Option<WebPhone<JsPhoneSink>>>,
    phone_shared: Option<Rc<RefCell<PhoneShared>>>,
}

struct RailParts {
    config: RemoteAppConfig,
    sink: JsRailSink,
    shared: Rc<RefCell<RailShared>>,
}

impl Session {
    fn send_touch_frame(&self, contacts: JsValue) -> Result<JsValue, IronError> {
        let shared = self.phone_shared.as_ref().map(|shared| *shared.borrow());
        let contacts = if shared.is_some() {
            parse_touch_contacts(contacts)?
        } else {
            Vec::new()
        };
        let Some(event) = admit_touch(shared.as_ref(), &contacts).map_err(anyhow::Error::msg)? else {
            return Ok(JsValue::FALSE);
        };
        self.input_events_tx
            .unbounded_send(RdpInputEvent::Touch(event))
            .context("send touch frame")?;
        Ok(JsValue::TRUE)
    }

    fn send_phone_message(&self, payload: JsValue) -> Result<JsValue, IronError> {
        let shared = self.phone_shared.as_ref().map(|shared| *shared.borrow());
        let payload = if shared.is_some() {
            payload
                .dyn_into::<js_sys::Uint8Array>()
                .map_err(|_| anyhow::anyhow!("phone_send expects a Uint8Array"))?
                .to_vec()
        } else {
            Vec::new()
        };
        if !admit_send(shared.as_ref(), &payload).map_err(anyhow::Error::msg)? {
            return Ok(JsValue::FALSE);
        }
        self.input_events_tx
            .unbounded_send(RdpInputEvent::Phone(payload))
            .context("send phone message")?;
        Ok(JsValue::TRUE)
    }

    fn send_rail_op(&self, op: Result<RailOp, String>) -> Result<JsValue, IronError> {
        if self.rail_shared.is_none() {
            return Err(remote_app_off());
        }
        let op = op.map_err(|error| IronError::from(anyhow::Error::msg(error)))?;
        let admitted = self
            .rail_shared
            .as_ref()
            .map_or(Ok(true), |shared| admit_op(&mut shared.borrow_mut(), &op))
            .map_err(|error| IronError::from(anyhow::Error::msg(error)))?;
        if !admitted {
            return Ok(JsValue::NULL);
        }
        self.input_events_tx
            .unbounded_send(RdpInputEvent::Rail(op))
            .context("send RAIL operation")?;
        Ok(JsValue::NULL)
    }

    fn h_send_inputs(&self, inputs: smallvec::SmallVec<[FastPathInputEvent; 2]>) -> Result<(), IronError> {
        if !inputs.is_empty() {
            trace!("Inputs: {inputs:?}");

            self.input_events_tx
                .unbounded_send(RdpInputEvent::FastPath(inputs))
                .context("Send input events to writer task")?;
        }

        Ok(())
    }

    fn set_cursor_style(&self, style: CursorStyle) -> Result<(), IronError> {
        let (kind, data, hotspot_x, hotspot_y) = match style {
            CursorStyle::Default => ("default", None, None, None),
            CursorStyle::Hidden => ("hidden", None, None, None),
            CursorStyle::Url {
                data,
                hotspot_x,
                hotspot_y,
            } => ("url", Some(data), Some(hotspot_x), Some(hotspot_y)),
        };

        let args = js_sys::Array::from_iter([
            JsValue::from_str(kind),
            JsValue::from(data),
            JsValue::from_f64(hotspot_x.unwrap_or_default().into()),
            JsValue::from_f64(hotspot_y.unwrap_or_default().into()),
        ]);

        // aktraen: defer the JS callback out of the current executor poll (see queue_microtask
        // above). Fire-and-forget: JS holds the once-closure until it runs, then frees it.
        let callback = self.set_cursor_style_callback.clone();
        let context = self.set_cursor_style_callback_context.clone();
        let deferred = Closure::once_into_js(move || {
            if let Err(e) = callback.apply(&context, &args) {
                error!("set cursor style callback failed: {e:?}");
            }
        });
        queue_microtask(deferred.unchecked_ref());

        Ok(())
    }
}

impl iron_remote_desktop::Session for Session {
    type SessionTerminationInfo = SessionTerminationInfo;
    type InputTransaction = InputTransaction;
    type ClipboardData = ClipboardData;
    type Error = IronError;

    async fn run(&self) -> Result<Self::SessionTerminationInfo, Self::Error> {
        let rdp_reader = self
            .rdp_reader
            .borrow_mut()
            .take()
            .context("RDP session can be started only once")?;

        let mut input_events = self
            .input_events_rx
            .borrow_mut()
            .take()
            .context("RDP session can be started only once")?;

        let connection_result = self
            .connection_result
            .borrow_mut()
            .take()
            .expect("run called only once");

        let mut clipboard = self.clipboard.borrow_mut().take().expect("run called only once");
        let mut wasm_printer = self.printer.borrow_mut().take().expect("run called only once");

        let mut framed = rdp_reader.into_framed();

        debug!("Initialize canvas");

        let desktop_width =
            NonZeroU32::new(u32::from(connection_result.desktop_size.width)).context("desktop width is zero")?;
        let desktop_height =
            NonZeroU32::new(u32::from(connection_result.desktop_size.height)).context("desktop height is zero")?;

        let mut gui =
            Canvas::new(self.render_canvas.clone(), desktop_width, desktop_height).context("canvas initialization")?;

        debug!("Canvas initialized");

        info!("Start RDP session");

        let mut image = DecodedImage::new(
            PixelFormat::RgbA32,
            connection_result.desktop_size.width,
            connection_result.desktop_size.height,
        );

        // Reused across frames so per-region extraction doesn't allocate on every draw.
        let mut draw_buffer = WriteBuf::new();

        // We retain the factory to drive the Deactivation-Reactivation Sequence locally.
        let activation_factory = connection_result.activation_factory;

        let rail_joined = connection_result
            .static_channels
            .get_channel_id_by_type::<RailClient>()
            .is_some();
        let mut active_stage = ActiveStageBuilder {
            static_channels: connection_result.static_channels,
            user_channel_id: connection_result.user_channel_id,
            io_channel_id: connection_result.io_channel_id,
            message_channel_id: connection_result.message_channel_id,
            share_id: connection_result.share_id,
            compression_type: connection_result.compression_type,
            enable_server_pointer: connection_result.enable_server_pointer,
            pointer_software_rendering: connection_result.pointer_software_rendering,
        }
        .build();

        let mut damage = self.graphics_region_callback.as_ref().map(|_| DamageBatch::default());
        let mut web_rail = match self.rail.borrow_mut().take() {
            Some(RailParts { config, sink, shared }) => {
                // RemoteApp only: forward window orders, and never let a malformed one end the session.
                active_stage.set_window_support_level(connection_result.window_support_level);
                active_stage.set_window_order_error_policy(WindowOrderErrorPolicy::Skip);
                let mut rail = WebRail::new(
                    config,
                    sink,
                    shared,
                    connection_result.desktop_size.width,
                    connection_result.desktop_size.height,
                );
                if !rail_joined {
                    rail.mark_unavailable("the server did not join the RAIL channel".to_owned());
                } else if let Some(frame) = rail_frame(&mut active_stage, &mut rail, |rail, client| rail.start(client))
                {
                    self.writer_tx
                        .unbounded_send(frame)
                        .context("Send frame to writer task")?;
                }
                Some(rail)
            }
            None => None,
        };
        let mut web_phone = self.phone.borrow_mut().take();

        // Timer interval for driving clipboard lock timeouts (5 second interval)
        let mut cleanup_interval = IntervalStream::new(5_000).fuse();

        let disconnect_reason = 'outer: loop {
            self.display_control_ready
                .set(active_stage.display_control_ready() == Some(true));

            let outputs = select! {
                frame = framed.read_pdu().fuse() => {
                    let (action, payload) = frame.context("read frame")?;
                    trace!(?action, frame_length = payload.len(), "Frame received");

                    active_stage.process(&mut image, action, &payload)?
                }
                input_events = input_events.next() => {
                    let event = input_events.context("read next input events")?;

                    match event {
                        RdpInputEvent::Cliprdr(message) => {
                            if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                                if let Some(svc_messages) = match message {
                                    ClipboardMessage::SendInitiateCopy(formats) => Some(
                                        cliprdr.initiate_copy(&formats)
                                            .context("cliprdr initiate copy")?
                                    ),
                                    ClipboardMessage::SendInitiateFileCopy(files) => Some(
                                        cliprdr.initiate_file_copy(files)
                                            .context("cliprdr initiate file copy")?
                                    ),
                                    ClipboardMessage::SendFormatData(response) => Some(
                                        cliprdr.submit_format_data(response)
                                            .context("cliprdr submit format data")?
                                    ),
                                    ClipboardMessage::SendInitiatePaste(format) => Some(
                                        cliprdr.initiate_paste(format)
                                            .context("cliprdr initiate paste")?
                                    ),
                                    ClipboardMessage::SendFileContentsRequest(request) => Some(
                                        cliprdr.request_file_contents(request)
                                            .context("cliprdr request file contents")?
                                    ),
                                    ClipboardMessage::SendFileContentsResponse(response) => Some(
                                        cliprdr.submit_file_contents(response)
                                            .context("cliprdr submit file contents")?
                                    ),
                                    ClipboardMessage::Error(e) => {
                                        error!(error = %e, "Clipboard backend error");
                                        None
                                    }
                                } {
                                    let frame = active_stage.process_svc_processor_messages(svc_messages)?;
                                    // Send the messages to the server
                                    vec![ActiveStageOutput::ResponseFrame(frame)]
                                } else {
                                    // No messages to send to the server
                                    Vec::new()
                                }
                            } else  {
                                warn!("Clipboard event received, but Cliprdr is not available");
                                Vec::new()
                            }
                        }
                        RdpInputEvent::ClipboardBackend(event) => {
                            use crate::clipboard::WasmClipboardBackendMessage;

                            // Handle messages that need direct cliprdr access
                            match event {
                                WasmClipboardBackendMessage::FileContentsRequestSend { stream_id, index, flags, position, size, clip_data_id } => {
                                    if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                                        let request = FileContentsRequest {
                                            stream_id,
                                            index,
                                            flags,
                                            position,
                                            requested_size: size,
                                            data_id: clip_data_id,
                                        };
                                        match cliprdr.request_file_contents(request) {
                                            Ok(svc_messages) => {
                                                let frame = active_stage.process_svc_processor_messages(svc_messages)?;
                                                vec![ActiveStageOutput::ResponseFrame(frame)]
                                            }
                                            Err(e) => {
                                                error!(error = %e, "File contents request failed");
                                                Vec::new()
                                            }
                                        }
                                    } else {
                                        warn!("Request file contents received, but Cliprdr is not available");
                                        Vec::new()
                                    }
                                }
                                WasmClipboardBackendMessage::FileContentsResponseSend { stream_id, is_error, data } => {
                                    if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                                        let response = if is_error {
                                            FileContentsResponse::new_error(stream_id)
                                        } else {
                                            FileContentsResponse::new_data_response(stream_id, data)
                                        };
                                        match cliprdr.submit_file_contents(response) {
                                            Ok(svc_messages) => {
                                                let frame = active_stage.process_svc_processor_messages(svc_messages)?;
                                                vec![ActiveStageOutput::ResponseFrame(frame)]
                                            }
                                            Err(e) => {
                                                error!(error = %e, "File contents submit failed");
                                                Vec::new()
                                            }
                                        }
                                    } else {
                                        warn!("Submit file contents received, but Cliprdr is not available");
                                        Vec::new()
                                    }
                                }
                                WasmClipboardBackendMessage::InitiateFileCopy { files } => {
                                    if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                                        // Convert FileMetadata to FileDescriptor using the
                                        // validated conversion that checks name length/emptiness
                                        // and sets proper file attributes.
                                        let file_descriptors: Vec<FileDescriptor> = files
                                            .into_iter()
                                            .filter_map(|f| match f.to_file_descriptor() {
                                                Ok(desc) => Some(desc),
                                                Err(e) => {
                                                    warn!(error = format!("{e:#}"), "Skipping file with invalid metadata");
                                                    None
                                                }
                                            })
                                            .collect();

                                        match cliprdr.initiate_file_copy(file_descriptors) {
                                            Ok(svc_messages) => {
                                                let frame = active_stage.process_svc_processor_messages(svc_messages)?;
                                                vec![ActiveStageOutput::ResponseFrame(frame)]
                                            }
                                            Err(e) => {
                                                error!(error = %e, "Initiate file copy failed");
                                                Vec::new()
                                            }
                                        }
                                    } else {
                                        warn!("Initiate file copy received, but Cliprdr is not available");
                                        Vec::new()
                                    }
                                }
                                // All other messages are forwarded to clipboard backend
                                other => {
                                    if let Some(clipboard) = &mut clipboard {
                                        clipboard.process_event(other)?;
                                    }
                                    Vec::new()
                                }
                            }
                        }
                        RdpInputEvent::FastPath(events) => {
                            active_stage.process_fastpath_input(&mut image, &events)
                                .context("fast path input events processing")?
                        }
                        RdpInputEvent::Resize { width, height, scale_factor, physical_size } => {
                            debug!(width, height, scale_factor, "Resize event received");
                            if width == 0 || height == 0 {
                                warn!("Resize event ignored: width or height is zero");
                                Vec::new()
                            } else if let Some(response_frame) = active_stage.encode_resize(width, height, scale_factor, physical_size) {
                                vec![ActiveStageOutput::ResponseFrame(response_frame?)]
                            } else {
                                debug!("Resize event ignored");
                                Vec::new()
                            }
                        },
                        RdpInputEvent::Printer(message) => {
                            // The printer backend lives inside the Rdpdr SVC
                            // processor (Send-only); the front-end
                            // `WasmPrinter` owns the JS callback (!Send) and
                            // lives here. Just forward the message.
                            if let Some(ref mut wasm_printer) = wasm_printer {
                                wasm_printer.process_message(message);
                            } else {
                                warn!("Printer event received, but no printer is configured");
                            }
                            Vec::new()
                        }
                        RdpInputEvent::Rail(op) => match web_rail.as_mut() {
                            Some(rail) => rail_frame(&mut active_stage, rail, |rail, client| rail.on_op(client, op))
                                .map(|frame| vec![ActiveStageOutput::ResponseFrame(frame)])
                                .unwrap_or_default(),
                            None => {
                                warn!("RAIL operation received, but RemoteApp is off");
                                Vec::new()
                            }
                        },
                        RdpInputEvent::Touch(event) => match active_stage.encode_rdpei_touch(event) {
                            Some(Ok(frame)) => vec![ActiveStageOutput::ResponseFrame(frame)],
                            Some(Err(error)) => {
                                warn!(%error, "Touch frame dropped");
                                Vec::new()
                            }
                            None => {
                                warn!("Touch frame dropped: the input channel is not open");
                                Vec::new()
                            }
                        },
                        RdpInputEvent::Phone(payload) => phone_frame(&mut active_stage, payload)
                            .map(|frame| vec![ActiveStageOutput::ResponseFrame(frame)])
                            .unwrap_or_default(),
                        RdpInputEvent::TerminateSession => {
                            active_stage.graceful_shutdown()
                                .context("graceful shutdown")?
                        }
                    }
                }
                _ = cleanup_interval.next() => {
                    let mut tick_outputs = Vec::new();
                    // Resend the RAIL initiation until xrdp answers, and end window resyncs.
                    if let Some(rail) = web_rail.as_mut()
                        && let Some(frame) = rail_frame(&mut active_stage, rail, |rail, client| rail.on_tick(client))
                    {
                        tick_outputs.push(ActiveStageOutput::ResponseFrame(frame));
                    }
                    // Drive clipboard lock timeout cleanup
                    tick_outputs.extend(if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                        match cliprdr.drive_timeouts() {
                            Ok(svc_messages) => {
                                let frame = active_stage.process_svc_processor_messages(svc_messages)?;
                                if !frame.is_empty() {
                                    vec![ActiveStageOutput::ResponseFrame(frame)]
                                } else {
                                    Vec::new()
                                }
                            }
                            Err(e) => {
                                warn!(error = %e, "Clipboard timeout cleanup failed");
                                Vec::new()
                            }
                        }
                    } else {
                        Vec::new()
                    });
                    tick_outputs
                }
            };

            for out in outputs {
                match out {
                    ActiveStageOutput::ResponseFrame(frame) => {
                        self.writer_tx
                            .unbounded_send(frame)
                            .context("Send frame to writer task")?;
                    }
                    ActiveStageOutput::GraphicsUpdate(region) => {
                        // Before extraction, which may widen the region to whole rows.
                        if let Some(damage) = damage.as_mut() {
                            damage.push(&region);
                        }
                        let region = extract_partial_image(&image, region, &mut draw_buffer);
                        gui.draw(draw_buffer.filled_mut(), region)
                            .context("draw updated region")?;
                        draw_buffer.clear();
                    }
                    ActiveStageOutput::PointerDefault => {
                        self.set_cursor_style(CursorStyle::Default)?;
                    }
                    ActiveStageOutput::PointerHidden => {
                        self.set_cursor_style(CursorStyle::Hidden)?;
                    }
                    ActiveStageOutput::PointerPosition { .. } => {
                        // Not applicable for web.
                    }
                    ActiveStageOutput::PointerBitmap(pointer) => {
                        // Maximum allowed cursor size for browsers is 32x32, because bigger sizes
                        // will cause the following issues:
                        // - cursors bigger than 128x128 are not supported in browsers.
                        // - cursors bigger than 32x32 will default to the system cursor if their
                        //   sprite does not fit in the browser's viewport, introducing an abrupt
                        //   cursor style change when the cursor is moved to the edge of the
                        //   browser window.
                        //
                        // Therefore, we need to scale the cursor sprite down to 32x32 if it is
                        // bigger than that.
                        const MAX_CURSOR_SIZE: u16 = 32;
                        // INVARIANT: 0 < scale <= 1.0
                        // INVARIANT: pointer.width * scale <= MAX_CURSOR_SIZE
                        // INVARIANT: pointer.height * scale <= MAX_CURSOR_SIZE
                        let scale = if pointer.width >= pointer.height && pointer.width > MAX_CURSOR_SIZE {
                            Some(f64::from(MAX_CURSOR_SIZE) / f64::from(pointer.width))
                        } else if pointer.height > MAX_CURSOR_SIZE {
                            Some(f64::from(MAX_CURSOR_SIZE) / f64::from(pointer.height))
                        } else {
                            None
                        };

                        let (png_width, png_height, hotspot_x, hotspot_y, rgba_buffer) = if let Some(scale) = scale {
                            // Per invariants: Following conversions will never saturate.
                            let scaled_width = f64_to_u16_saturating_cast(f64::from(pointer.width) * scale);
                            let scaled_height = f64_to_u16_saturating_cast(f64::from(pointer.height) * scale);
                            let hotspot_x = f64_to_u16_saturating_cast(f64::from(pointer.hotspot_x) * scale);
                            let hotspot_y = f64_to_u16_saturating_cast(f64::from(pointer.hotspot_y) * scale);

                            // Per invariants: scaled_width * scaled_height * 4 <= 32 * 32 * 4 < usize::MAX
                            #[expect(clippy::arithmetic_side_effects)]
                            let resized_rgba_buffer_size = usize::from(scaled_width * scaled_height * 4);

                            let mut rgba_resized = vec![0u8; resized_rgba_buffer_size];
                            let mut resizer = resize::new(
                                usize::from(pointer.width),
                                usize::from(pointer.height),
                                usize::from(scaled_width),
                                usize::from(scaled_height),
                                resize::Pixel::RGBA8P,
                                resize::Type::Lanczos3,
                            )
                            .context("failed to initialize cursor resizer")?;

                            resizer
                                .resize(pointer.bitmap_data.as_pixels(), rgba_resized.as_pixels_mut())
                                .context("failed to resize cursor")?;

                            (
                                scaled_width,
                                scaled_height,
                                hotspot_x,
                                hotspot_y,
                                Cow::Owned(rgba_resized),
                            )
                        } else {
                            (
                                pointer.width,
                                pointer.height,
                                pointer.hotspot_x,
                                pointer.hotspot_y,
                                Cow::Borrowed(pointer.bitmap_data.as_slice()),
                            )
                        };

                        // Encode PNG.
                        let mut png_buffer = Vec::new();
                        {
                            let mut encoder =
                                png::Encoder::new(&mut png_buffer, u32::from(png_width), u32::from(png_height));

                            encoder.set_color(png::ColorType::Rgba);
                            encoder.set_depth(png::BitDepth::Eight);
                            encoder.set_compression(png::Compression::Fast);
                            let mut writer = encoder.write_header().context("PNG encoder header write failed")?;
                            writer
                                .write_image_data(&rgba_buffer)
                                .context("failed to encode pointer PNG")?;
                        }

                        // Encode PNG into Base64 data URL.
                        let mut style = "data:image/png;base64,".to_owned();
                        base64::engine::general_purpose::STANDARD.encode_string(png_buffer, &mut style);

                        self.set_cursor_style(CursorStyle::Url {
                            data: style,
                            hotspot_x,
                            hotspot_y,
                        })?;
                    }
                    ActiveStageOutput::MonitorLayout(monitors) => {
                        debug!(
                            monitor_count = monitors.len(),
                            "Received remote monitor layout without multi-monitor support"
                        );
                    }
                    ActiveStageOutput::WindowingOrders(orders) => {
                        // Only RemoteApp sessions track windows; the component itself draws the desktop.
                        if let Some(rail) = web_rail.as_mut() {
                            rail.on_windowing_orders(&orders);
                        }
                    }
                    ActiveStageOutput::DeactivateAll => {
                        // Execute the Deactivation-Reactivation Sequence:
                        // https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
                        debug!("Received Server Deactivate All PDU, executing Deactivation-Reactivation Sequence");

                        // The canvas is resized once the sequence completes, to the size the server
                        // announced, and the page is told in the same step so it never shows the old
                        // frame stretched to the new backing size.
                        let mut connection_activation = activation_factory.create();
                        let mut buf = WriteBuf::new();
                        'activation_seq: loop {
                            let written =
                                single_sequence_step_read(&mut framed, &mut connection_activation, &mut buf).await?;

                            if written.size().is_some() {
                                self.writer_tx
                                    .unbounded_send(buf.filled().to_vec())
                                    .context("Send frame to writer task")?;
                            }

                            if let ConnectionActivationState::Finalized {
                                desktop_size,
                                share_id,
                                input_flags: _,
                                enable_server_pointer,
                                pointer_software_rendering,
                                static_channel_chunk_size,
                                window_support_level,
                                ..
                            } = connection_activation.connection_activation_state()
                            {
                                debug!("Deactivation-Reactivation Sequence completed");
                                image = DecodedImage::new(PixelFormat::RgbA32, desktop_size.width, desktop_size.height);
                                // The server may settle on a size other than the one requested
                                // (or resize on its own), so the canvas follows what it announced.
                                if let (Some(width), Some(height)) = (
                                    NonZeroU32::new(u32::from(desktop_size.width)),
                                    NonZeroU32::new(u32::from(desktop_size.height)),
                                ) {
                                    gui.resize(width, height);
                                }
                                if let Some(callback) = &self.canvas_resized_callback {
                                    if let Err(error) = callback.call0(&JsValue::NULL) {
                                        warn!(?error, "canvas resized callback failed");
                                    }
                                }
                                if !active_stage.reactivate(
                                    connection_activation.io_channel_id(),
                                    connection_activation.user_channel_id(),
                                    share_id,
                                    enable_server_pointer,
                                    pointer_software_rendering,
                                    static_channel_chunk_size,
                                ) {
                                    return Err(IronError::from(anyhow::anyhow!("invalid static channel chunk size")));
                                }
                                active_stage.set_window_support_level(window_support_level);
                                // xrdp re-announces its windows for the new work area.
                                if let Some(rail) = web_rail.as_mut()
                                    && let Some(frame) = rail_frame(&mut active_stage, rail, |rail, client| {
                                        Ok(rail.on_desktop_resized(client, desktop_size.width, desktop_size.height))
                                    })
                                {
                                    self.writer_tx
                                        .unbounded_send(frame)
                                        .context("Send frame to writer task")?;
                                }
                                break 'activation_seq;
                            }
                        }
                    }
                    ActiveStageOutput::MultitransportRequest(pdu) => {
                        debug!(
                            request_id = pdu.request_id,
                            requested_protocol = ?pdu.requested_protocol,
                            "Multitransport request received (UDP transport not implemented)"
                        );
                    }
                    ActiveStageOutput::AutoDetect(request) => {
                        debug!(?request, "Auto-detect");
                    }
                    ActiveStageOutput::AutoReconnectCookie(_) => {
                        debug!("Server Auto-Reconnect Cookie received (automatic reconnection not implemented)");
                    }
                    ActiveStageOutput::AutoReconnectFailed => {
                        return Err(anyhow::Error::msg("automatic reconnect rejected by server").into());
                    }
                    ActiveStageOutput::SaveSessionInfo { logon_complete: true } => {
                        debug!("RDP login complete");
                    }
                    ActiveStageOutput::SaveSessionInfo { logon_complete: false } => {
                        debug!("RDP session info notification");
                    }
                    ActiveStageOutput::Terminate(reason) => break 'outer reason,
                }
            }

            if let Some(rail) = web_rail.as_mut()
                && let Some(client) = active_stage.get_svc_processor_mut::<RailClient>()
            {
                rail.drain_channel_events(client);
            }
            if let Some(phone) = web_phone.as_mut() {
                let touch_ready = active_stage.rdpei_can_send_touch();
                let mut channel = active_stage.get_dvc_mut::<PhoneChannelClient>();
                phone.sync(channel.as_mut().map(|channel| channel.processor_mut()), touch_ready);
            }
            if let (Some(batch), Some(callback)) = (damage.as_mut(), self.graphics_region_callback.as_ref()) {
                let regions = batch.take();
                if !regions.is_empty() {
                    crate::rail::js::defer_call(callback, crate::rail::js::regions(&regions));
                }
            }
        };

        info!(%disconnect_reason, "RDP session terminated");

        Ok(SessionTerminationInfo {
            reason: disconnect_reason,
        })
    }

    fn desktop_size(&self) -> DesktopSize {
        DesktopSize {
            width: self.desktop_size.width,
            height: self.desktop_size.height,
        }
    }

    fn apply_inputs(&self, transaction: Self::InputTransaction) -> Result<(), Self::Error> {
        let inputs = self.input_database.borrow_mut().apply(transaction);
        self.h_send_inputs(inputs)
    }

    fn release_all_inputs(&self) -> Result<(), Self::Error> {
        let inputs = self.input_database.borrow_mut().release_all();
        self.h_send_inputs(inputs)
    }

    fn synchronize_lock_keys(
        &self,
        scroll_lock: bool,
        num_lock: bool,
        caps_lock: bool,
        kana_lock: bool,
    ) -> Result<(), Self::Error> {
        use ironrdp::pdu::input::fast_path::FastPathInput;

        let event = ironrdp::input::synchronize_event(scroll_lock, num_lock, caps_lock, kana_lock);
        let fastpath_input = FastPathInput::single(event);

        let frame = ironrdp::core::encode_vec(&fastpath_input).context("FastPathInput encoding")?;

        self.writer_tx
            .unbounded_send(frame)
            .context("Send frame to writer task")?;

        Ok(())
    }

    fn shutdown(&self) -> Result<(), Self::Error> {
        self.input_events_tx
            .unbounded_send(RdpInputEvent::TerminateSession)
            .context("failed to send terminate session event to writer task")?;

        Ok(())
    }

    async fn on_clipboard_paste(&self, content: &Self::ClipboardData) -> Result<(), Self::Error> {
        self.input_events_tx
            .unbounded_send(RdpInputEvent::ClipboardBackend(
                WasmClipboardBackendMessage::LocalClipboardChanged(content.clone()),
            ))
            .context("send clipboard backend event")?;

        Ok(())
    }

    fn resize(
        &self,
        width: u32,
        height: u32,
        scale_factor: Option<u32>,
        physical_width: Option<u32>,
        physical_height: Option<u32>,
    ) {
        if self
            .input_events_tx
            .unbounded_send(RdpInputEvent::Resize {
                width,
                height,
                scale_factor,
                physical_size: physical_width.and_then(|width| physical_height.map(|height| (width, height))),
            })
            .is_err()
        {
            warn!("Failed to send resize event, receiver is closed");
        }
    }

    fn supports_unicode_keyboard_shortcuts(&self) -> bool {
        // RDP does not support Unicode keyboard shortcuts.
        // When key combinations are executed, only plain scancode events are allowed to function correctly.
        false
    }

    fn invoke_extension(&self, ext: Extension) -> Result<JsValue, Self::Error> {
        // File transfer operations are protocol-specific (RDPECLIP) and routed
        // through invoke_extension rather than dedicated Session trait methods
        // to keep the iron-remote-desktop trait surface protocol-agnostic.
        iron_remote_desktop::extension_match! {
            match ext;
            |display_control_ready: JsValue| {
                let _ = display_control_ready;
                return Ok(JsValue::from_bool(self.display_control_ready.get()));
            };
            |rail_execute: JsValue| {
                let obj = into_object(rail_execute)?;
                let op = RailOp::execute(
                    get_string(&obj, "exe")?,
                    get_string_opt(&obj, "work_dir")?.unwrap_or_default(),
                    get_string_opt(&obj, "args")?.unwrap_or_default(),
                );
                return self.send_rail_op(op);
            };
            |rail_activate: JsValue| {
                let obj = into_object(rail_activate)?;
                let op = RailOp::Activate {
                    window_id: get_u32(&obj, "id")?,
                    enabled: get_bool_opt(&obj, "enabled")?.unwrap_or(true),
                };
                return self.send_rail_op(Ok(op));
            };
            |rail_sys_command: JsValue| {
                let obj = into_object(rail_sys_command)?;
                let op = RailOp::sys_command(get_u32(&obj, "id")?, &get_string(&obj, "command")?);
                return self.send_rail_op(op);
            };
            |rail_window_move: JsValue| {
                let obj = into_object(rail_window_move)?;
                let op = RailOp::window_move(
                    get_u32(&obj, "id")?,
                    get_i32(&obj, "left")?,
                    get_i32(&obj, "top")?,
                    get_u32(&obj, "width")?,
                    get_u32(&obj, "height")?,
                );
                return self.send_rail_op(op);
            };
            |rail_set_work_area: JsValue| {
                let obj = into_object(rail_set_work_area)?;
                let op = RailOp::set_work_area(
                    get_u32(&obj, "left")?,
                    get_u32(&obj, "top")?,
                    get_u32(&obj, "width")?,
                    get_u32(&obj, "height")?,
                );
                return self.send_rail_op(op);
            };
            |rail_resync: JsValue| {
                let _ = rail_resync;
                return self.send_rail_op(Ok(RailOp::Resync));
            };
            |touch_frame: JsValue| {
                return self.send_touch_frame(touch_frame);
            };
            |phone_send: JsValue| {
                return self.send_phone_message(phone_send);
            };
            |rail_state: JsValue| {
                let _ = rail_state;
                let shared = self.rail_shared.as_ref().ok_or_else(remote_app_off)?;
                return Ok(crate::rail::js::shared(&shared.borrow()));
            };
            |request_file_contents: JsValue| {
                let obj = into_object(request_file_contents)?;
                let stream_id = get_u32(&obj, "stream_id")?;
                let file_index = get_i32(&obj, "file_index")?;
                let flags = get_u32(&obj, "flags")?;
                let position = get_u64(&obj, "position")?;
                let size = get_u32(&obj, "size")?;
                let clip_data_id = get_u32_opt(&obj, "clip_data_id")?;

                self.input_events_tx
                    .unbounded_send(RdpInputEvent::ClipboardBackend(
                        WasmClipboardBackendMessage::FileContentsRequestSend {
                            stream_id,
                            index: file_index,
                            flags: FileContentsFlags::from_bits_truncate(flags),
                            position,
                            size,
                            clip_data_id,
                        },
                    ))
                    .context("send file contents request")
                    .map_err(IronError::from)?;

                return Ok(JsValue::NULL);
            };
            |submit_file_contents: JsValue| {
                let obj = into_object(submit_file_contents)?;
                let stream_id = get_u32(&obj, "stream_id")?;
                let is_error = get_bool(&obj, "is_error")?;
                let data_val = js_sys::Reflect::get(&obj, &JsValue::from_str("data"))
                    .map_err(|e| IronError::from(anyhow::anyhow!("get property `data`: {e:?}")))?;
                let data = js_sys::Uint8Array::new(&data_val).to_vec();

                self.input_events_tx
                    .unbounded_send(RdpInputEvent::ClipboardBackend(
                        WasmClipboardBackendMessage::FileContentsResponseSend {
                            stream_id,
                            is_error,
                            data,
                        },
                    ))
                    .context("send file contents response")
                    .map_err(IronError::from)?;

                return Ok(JsValue::NULL);
            };
            |initiate_file_copy: JsValue| {
                let file_list = parse_file_metadata_array(initiate_file_copy)?;

                self.input_events_tx
                    .unbounded_send(RdpInputEvent::ClipboardBackend(
                        WasmClipboardBackendMessage::InitiateFileCopy { files: file_list },
                    ))
                    .context("send initiate file copy")
                    .map_err(IronError::from)?;

                return Ok(JsValue::NULL);
            };
        }

        Err(
            IronError::from(anyhow::Error::msg(format!("unknown extension: {}", ext.ident())))
                .with_kind(IronErrorKind::General),
        )
    }
}

fn into_object(val: JsValue) -> Result<js_sys::Object, IronError> {
    val.dyn_into::<js_sys::Object>()
        .map_err(|_| anyhow::anyhow!("expected object").into())
}

fn get_u32(obj: &js_sys::Object, key: &str) -> Result<u32, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    let f = val
        .as_f64()
        .with_context(|| format!("invalid type for property `{key}`"))?;
    Ok(f64_to_u32_saturating_cast(f))
}

fn get_i32(obj: &js_sys::Object, key: &str) -> Result<i32, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    let f = val
        .as_f64()
        .with_context(|| format!("invalid type for property `{key}`"))?;
    Ok(f64_to_i32_saturating_cast(f))
}

fn get_u64(obj: &js_sys::Object, key: &str) -> Result<u64, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    let f = val
        .as_f64()
        .with_context(|| format!("invalid type for property `{key}`"))?;
    // Validate integer precision before casting
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if !f.is_finite() || f < 0.0 || f.fract() != 0.0 || f > MAX_SAFE_INTEGER {
        return Err(anyhow::anyhow!(
            "property `{key}` must be a finite non-negative integer <= Number.MAX_SAFE_INTEGER (got: {f})"
        )
        .into());
    }
    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(f as u64)
}

fn get_bool(obj: &js_sys::Object, key: &str) -> Result<bool, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    val.as_bool()
        .with_context(|| format!("invalid type for property `{key}`"))
        .map_err(Into::into)
}

fn get_optional_value(obj: &js_sys::Object, key: &str) -> Result<Option<JsValue>, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    Ok((!val.is_undefined() && !val.is_null()).then_some(val))
}

fn get_string_opt(obj: &js_sys::Object, key: &str) -> Result<Option<String>, IronError> {
    get_optional_value(obj, key)?
        .map(|val| {
            val.as_string()
                .with_context(|| format!("invalid type for property `{key}`"))
                .map_err(Into::into)
        })
        .transpose()
}

fn get_string(obj: &js_sys::Object, key: &str) -> Result<String, IronError> {
    get_string_opt(obj, key)?
        .with_context(|| format!("missing property `{key}`"))
        .map_err(Into::into)
}

fn get_bool_opt(obj: &js_sys::Object, key: &str) -> Result<Option<bool>, IronError> {
    get_optional_value(obj, key)?
        .map(|val| {
            val.as_bool()
                .with_context(|| format!("invalid type for property `{key}`"))
                .map_err(Into::into)
        })
        .transpose()
}

/// Parses the `touch_frame` operation value: `[{ id, x, y, state }]`.
fn parse_touch_contacts(value: JsValue) -> Result<Vec<TouchInput>, IronError> {
    let contacts = value
        .dyn_into::<js_sys::Array>()
        .map_err(|_| anyhow::anyhow!("touch_frame expects an array of contacts"))?;
    contacts
        .iter()
        .map(|contact| {
            let obj = into_object(contact)?;
            Ok(TouchInput {
                id: get_f64(&obj, "id")?,
                x: get_f64(&obj, "x")?,
                y: get_f64(&obj, "y")?,
                state: get_string(&obj, "state")?,
            })
        })
        .collect()
}

fn get_f64(obj: &js_sys::Object, key: &str) -> Result<f64, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    val.as_f64()
        .with_context(|| format!("invalid type for property `{key}`"))
        .map_err(Into::into)
}

/// Encodes an `AKTPHONE` message on the open channel; a closed channel drops it.
fn phone_frame(active_stage: &mut ActiveStage, payload: Vec<u8>) -> Option<Vec<u8>> {
    let Some(channel_id) = active_stage
        .get_dvc::<PhoneChannelClient>()
        .map(|channel| channel.channel_id())
    else {
        warn!("Phone message dropped: the AKTPHONE channel is not open");
        return None;
    };
    let result = encode_phone_message(channel_id, payload)
        .map_err(|error| error.to_string())
        .and_then(|messages| {
            active_stage
                .encode_dvc_messages(messages)
                .map_err(|error| error.to_string())
        });
    match result {
        Ok(frame) => Some(frame),
        Err(error) => {
            warn!(%error, "Phone message dropped");
            None
        }
    }
}

fn remote_app_off() -> IronError {
    IronError::from(anyhow::Error::msg("RemoteApp is not enabled for this session"))
}

/// Parses the `remote_app` extension value:
/// `{ alternate_shell: string, work_dir?: string, bootstrap_executable?: string, max_init_attempts?: number }`.
fn parse_remote_app(value: JsValue) -> anyhow::Result<RemoteAppConfig> {
    let obj = value
        .dyn_into::<js_sys::Object>()
        .map_err(|_| anyhow::anyhow!("expected object"))?;
    let error = |error: IronError| anyhow::anyhow!("{}", iron_remote_desktop::IronError::backtrace(&error));
    let mut config = RemoteAppConfig::new(get_string(&obj, "alternate_shell").map_err(error)?);
    if let Some(work_dir) = get_string_opt(&obj, "work_dir").map_err(error)? {
        config.work_dir = work_dir;
    }
    if let Some(bootstrap) = get_string_opt(&obj, "bootstrap_executable").map_err(error)? {
        anyhow::ensure!(!bootstrap.is_empty(), "bootstrap_executable must not be empty");
        config.bootstrap_executable = bootstrap;
    }
    if let Some(attempts) = get_u32_opt(&obj, "max_init_attempts").map_err(error)? {
        anyhow::ensure!(attempts > 0, "max_init_attempts must be positive");
        config.max_init_attempts = attempts;
    }
    Ok(config)
}

/// Runs a RAIL operation on the session's RAIL channel and encodes what it sends.
///
/// A RAIL error never ends the session: an operation error is logged and dropped, and a channel
/// that cannot carry the messages makes RAIL unavailable.
fn rail_frame(
    active_stage: &mut ActiveStage,
    rail: &mut WebRail<JsRailSink>,
    operation: impl FnOnce(&mut WebRail<JsRailSink>, &mut RailClient) -> PduResult<RailSvcMessages>,
) -> Option<Vec<u8>> {
    let client = active_stage.get_svc_processor_mut::<RailClient>()?;
    let messages: Vec<SvcMessage> = match operation(rail, client) {
        Ok(messages) => messages.into(),
        Err(error) => {
            warn!(%error, "RAIL operation failed");
            return None;
        }
    };
    if messages.is_empty() {
        return None;
    }
    match active_stage.process_svc_processor_messages(RailSvcMessages::from(messages)) {
        Ok(frame) => Some(frame),
        Err(error) => {
            rail.mark_unavailable(format!("the RAIL channel cannot be used: {error}"));
            None
        }
    }
}

fn get_u32_opt(obj: &js_sys::Object, key: &str) -> Result<Option<u32>, IronError> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    let f = val
        .as_f64()
        .with_context(|| format!("invalid type for property `{key}`"))?;
    Ok(Some(f64_to_u32_saturating_cast(f)))
}

fn parse_print_job_stream_callbacks(callbacks: JsValue) -> anyhow::Result<JsPrinterStreamCallbacks> {
    let callbacks = callbacks
        .dyn_into::<js_sys::Object>()
        .map_err(|_| anyhow::anyhow!("expected object"))?;

    Ok(JsPrinterStreamCallbacks {
        on_job_start: get_optional_function(&callbacks, "onJobStart")?,
        on_job_data: get_required_function(&callbacks, "onJobData")?,
        on_job_complete: get_required_function(&callbacks, "onJobComplete")?,
        on_job_error: get_optional_function(&callbacks, "onJobError")?,
    })
}

fn get_required_function(obj: &js_sys::Object, key: &str) -> anyhow::Result<js_sys::Function> {
    get_optional_function(obj, key)?.with_context(|| format!("missing function `{key}`"))
}

fn get_optional_function(obj: &js_sys::Object, key: &str) -> anyhow::Result<Option<js_sys::Function>> {
    let val = js_sys::Reflect::get(obj, &JsValue::from_str(key))
        .map_err(|e| anyhow::anyhow!("get property `{key}`: {e:?}"))?;

    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }

    val.dyn_into::<js_sys::Function>()
        .map(Some)
        .map_err(|_| anyhow::anyhow!("property `{key}` must be a function"))
}

#[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn f64_to_u32_saturating_cast(f: f64) -> u32 {
    f.clamp(0.0, f64::from(u32::MAX)) as u32
}

#[expect(clippy::as_conversions, clippy::cast_possible_truncation)]
fn f64_to_i32_saturating_cast(f: f64) -> i32 {
    f.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Parse a JsValue (expected to be a JS array of file metadata objects)
/// into a `Vec<FileMetadata>`.
fn parse_file_metadata_array(files: JsValue) -> Result<Vec<FileMetadata>, IronError> {
    let js_array = js_sys::Array::from(&files);
    #[expect(
        clippy::as_conversions,
        reason = "JavaScript array length is u32, safe to convert to usize"
    )]
    let mut file_list = Vec::with_capacity(js_array.length() as usize);

    for i in 0..js_array.length() {
        let file_obj = js_array.get(i);
        let name = js_sys::Reflect::get(&file_obj, &JsValue::from_str("name"))
            .ok()
            .and_then(|v| v.as_string())
            .context("file name is required")?;
        let size_f64 = js_sys::Reflect::get(&file_obj, &JsValue::from_str("size"))
            .ok()
            .and_then(|v| v.as_f64())
            .context("file size is required")?;
        // JS numbers are f64; reject fractional or out-of-safe-integer-range values
        // to avoid silent truncation when casting to u64
        const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
        if !size_f64.is_finite() || size_f64 < 0.0 || size_f64.fract() != 0.0 || size_f64 > MAX_SAFE_INTEGER {
            return Err(anyhow::anyhow!(
                "file size must be a finite non-negative integer <= Number.MAX_SAFE_INTEGER (got: {size_f64})"
            )
            .into());
        }
        #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let size = size_f64 as u64;

        let last_modified_f64 = js_sys::Reflect::get(&file_obj, &JsValue::from_str("lastModified"))
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        // Store as JS timestamp (ms since Unix epoch). FileMetadata::to_file_descriptor()
        // handles the conversion to Windows FILETIME for the wire format.
        const MAX_SAFE_TS: f64 = 9_007_199_254_740_991.0;
        #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let last_modified = if last_modified_f64.is_finite()
            && (0.0..=MAX_SAFE_TS).contains(&last_modified_f64)
            && last_modified_f64.fract() == 0.0
        {
            last_modified_f64 as u64
        } else {
            0
        };

        let path = js_sys::Reflect::get(&file_obj, &JsValue::from_str("path"))
            .ok()
            .and_then(|v| v.as_string())
            .filter(|s| !s.is_empty());

        let is_directory = js_sys::Reflect::get(&file_obj, &JsValue::from_str("isDirectory"))
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        file_list.push(FileMetadata {
            name,
            path,
            size,
            last_modified,
            is_directory,
        });
    }

    Ok(file_list)
}

fn build_config(
    username: String,
    password: String,
    domain: Option<String>,
    client_name: String,
    desktop_size: DesktopSize,
    legacy_graphics: bool,
    remote_app: Option<&RemoteAppConfig>,
) -> connector::Config {
    // Win7-class servers need 32-bpp lossless bitmaps and no advertised codecs.
    let bitmap = if legacy_graphics {
        connector::BitmapConfig {
            color_depth: 32,
            lossy_compression: false,
            codecs: BitmapCodecs(Vec::new()),
        }
    } else {
        connector::BitmapConfig {
            // aktraen: 32, not upstream's 16. At 16bpp xrdp sends interleaved-RLE bitmaps that
            // IronRDP's decoder desyncs on ("Invalid RLE-compressed bitmap: not enough bytes")
            // AND xrdp only creates its RemoteFX encoder for a >= 24bpp session, so 16bpp also
            // silently degrades the whole stream to painter bitmaps.
            color_depth: 32,
            lossy_compression: true,
            codecs: client_codecs_capabilities(&[]).expect("can't panic for &[]"),
        }
    };

    // aktraen: xrdp only auto-logs-in when the Client Info PDU carries INFO_AUTOLOGON;
    // supplying username+password is NOT sufficient (proven live: "no autologin detected,
    // draw login window"). The published WASM hardcodes this false (TODO(#327)). Derive it
    // from credential presence — FreeRDP's own semantics (/u + /p implies autologon) — so the
    // relay-supplied desktop credential lands the trainee on XFCE, not the xrdp login dialog.
    let autologon = !username.is_empty() && !password.is_empty();
    connector::Config {
        credentials: Credentials::UsernamePassword { username, password },
        domain,
        // TODO(#327): expose these options from the WASM module.
        enable_tls: true,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        keyboard_type: ironrdp::pdu::gcc::KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_layout: 0x0000_040C, // French (fr-FR): xrdp pins the guest XKB to "fr" at session start, so accents are native scancodes (reach xkb terminals like Alacritty), not Unicode injection
        keyboard_functional_keys_count: 12,
        connection_type: ironrdp::pdu::gcc::ConnectionType::Lan,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: connector::DesktopSize {
            width: desktop_size.width,
            height: desktop_size.height,
        },
        monitor_layout: None,
        bitmap: Some(bitmap),
        #[expect(
            clippy::arithmetic_side_effects,
            reason = "fine unless we end up with an insanely big version"
        )]
        client_build: semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .map_or(0, |version| version.major * 100 + version.minor * 10 + version.patch)
            .pipe(u32::try_from)
            .expect("fine until major ~42949672"),
        client_name,
        // NOTE: hardcode this value like in freerdp
        // https://github.com/FreeRDP/FreeRDP/blob/4e24b966c86fdf494a782f0dfcfc43a057a2ea60/libfreerdp/core/settings.c#LL49C34-L49C70
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        platform: ironrdp::pdu::rdp::capability_sets::MajorPlatformType::UNSPECIFIED,
        compression_type: None,
        enable_server_pointer: false,
        autologon,
        enable_audio_playback: false,
        enable_audio_capture: false,
        request_data: None,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        performance_flags: PerformanceFlags::default(),
        desktop_scale_factor: 0,
        hardware_id: None,
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        // RemoteApp sessions name their xrdp session through the alternate shell.
        alternate_shell: remote_app.map(|app| app.alternate_shell.clone()).unwrap_or_default(),
        work_dir: remote_app.map(|app| app.work_dir.clone()).unwrap_or_default(),
        remote_application_mode: remote_app.is_some(),
        rail_support_level: ironrdp::pdu::rdp::capability_sets::RailSupportLevel::SUPPORTED,
        remote_application_send_alternate_shell: remote_app.is_some(),
    }
}

async fn writer_task(
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    rdp_writer: WriteHalf<WebSocket>,
    outbound_limit: Option<usize>,
) {
    debug!("writer task started");

    async fn inner(
        mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
        mut rdp_writer: WriteHalf<WebSocket>,
        outbound_limit: Option<usize>,
    ) -> anyhow::Result<()> {
        while let Some(frame) = rx.next().await {
            match outbound_limit {
                Some(max_size) if frame.len() > max_size => {
                    // Send in chunks.
                    for chunk in frame.chunks(max_size) {
                        rdp_writer.write_all(chunk).await.context("couldn't write chunk")?;
                        rdp_writer.flush().await.context("couldn't flush chunk")?;
                    }
                }
                _ => {
                    // Send complete frame (default case).
                    rdp_writer.write_all(&frame).await.context("couldn't write frame")?;
                    rdp_writer.flush().await.context("couldn't flush frame")?;
                }
            }
        }

        Ok(())
    }

    match inner(rx, rdp_writer, outbound_limit).await {
        Ok(()) => debug!("writer task ended gracefully"),
        Err(e) => error!("writer task ended unexpectedly: {e:#}"),
    }
}

struct ConnectParams {
    ws: WebSocket,
    config: connector::Config,
    proxy_auth_token: String,
    destination: String,
    pcb: Option<String>,
    vmconnect: Option<String>,
    kdc_proxy_url: Option<String>,
    clipboard_backend: Option<WasmClipboardBackend>,
    printer_backend: Option<WasmPrinterBackend>,
    printer_device_id: u32,
    printer_name: String,
    printer_driver_name: String,
    /// Matches the `client_name` in the connector config; used as the
    /// `computer_name` when constructing the `Rdpdr` processor.
    computer_name: String,
    use_display_control: bool,
    /// Attached for RemoteApp sessions only.
    rail_client: Option<RailClient>,
    /// Attaches RDPEI and `AKTPHONE` for phone sessions.
    phone: bool,
}

fn default_printer_driver_name() -> String {
    printer_driver_name_for_macos_major_version(browser_macos_major_version()).to_owned()
}

fn printer_driver_name_for_macos_major_version(macos_major_version: Option<u32>) -> &'static str {
    if macos_major_version.is_some_and(|major| 14 <= major) {
        MICROSOFT_PRINT_TO_PDF_DRIVER_NAME
    } else {
        DEFAULT_PRINTER_DRIVER_NAME
    }
}

#[cfg(target_arch = "wasm32")]
fn browser_macos_major_version() -> Option<u32> {
    let user_agent = web_sys::window()?.navigator().user_agent().ok()?;
    macos_major_version_from_user_agent(&user_agent)
}

#[cfg(not(target_arch = "wasm32"))]
fn browser_macos_major_version() -> Option<u32> {
    None
}

#[cfg(any(target_arch = "wasm32", test))]
fn macos_major_version_from_user_agent(user_agent: &str) -> Option<u32> {
    let (_, version) = user_agent.split_once("Mac OS X ")?;
    version
        .split(|ch: char| !ch.is_ascii_digit())
        .next()
        .and_then(|major| major.parse().ok())
}

async fn connect(
    ConnectParams {
        ws,
        config,
        proxy_auth_token,
        destination,
        pcb,
        vmconnect,
        kdc_proxy_url,
        clipboard_backend,
        printer_backend,
        printer_device_id,
        printer_name,
        printer_driver_name,
        computer_name,
        use_display_control,
        rail_client,
        phone,
    }: ConnectParams,
) -> Result<(connector::ConnectionResult, LocalFuturesFramed<WebSocket>), IronError> {
    let mut framed = LocalFuturesFramed::new(ws);

    // In web browser environments, we do not have an easy access to the local address of the socket.
    let dummy_client_addr = core::net::SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 33899));

    let mut connector = ClientConnector::new(config, dummy_client_addr);

    if let Some(clipboard_backend) = clipboard_backend {
        connector.attach_static_channel(CliprdrClient::new(Box::new(clipboard_backend)));
    }

    if let Some(printer_backend) = printer_backend {
        // Windows servers only speak on RDPDR when RDPSND is advertised too
        // (MS-RDPEFS Appendix A<1>). We do not play audio in the web client,
        // but the no-op RDPSND processor satisfies that channel dependency.
        connector.attach_static_channel(Rdpsnd::new(Box::new(NoopRdpsndBackend)));
        connector.attach_static_channel(
            Rdpdr::new(Box::new(printer_backend), computer_name).with_printer_driver(
                printer_device_id,
                printer_name,
                printer_driver_name,
            ),
        );
    }

    if let Some(rail_client) = rail_client {
        connector.attach_static_channel(rail_client);
    }

    if use_display_control || phone {
        let mut drdynvc = DrdynvcClient::new();
        if use_display_control {
            drdynvc = drdynvc.with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new())));
        }
        if phone {
            drdynvc = drdynvc
                .with_dynamic_channel(RdpeiClient::default())
                .with_dynamic_channel(PhoneChannelClient::default());
        }
        connector.attach_static_channel(drdynvc);
    }

    let kerberos_config = url::Url::parse(kdc_proxy_url.unwrap_or_default().as_str())
        .ok()
        .map(|url| KerberosConfig {
            kdc_proxy_url: Some(url),
            // HACK: It's supposed to be the computer name of the client, but since it's not easy to retrieve this information in the browser,
            // we set the destination hostname instead because it happens to work.
            hostname: destination.clone(),
        });

    let mut network_client = WasmNetworkClient;
    let server_name = connector::ServerName::from(destination.as_str());
    let (upgraded, server_public_key) = connect_rdcleanpath(
        &mut framed,
        &mut connector,
        &mut network_client,
        RDCleanPathConnectParams {
            server_name: server_name.clone(),
            destination: destination.clone(),
            proxy_auth_token,
            pcb,
            vmconnect,
            kerberos_config: kerberos_config.clone(),
        },
    )
    .await?;

    let connection_result = ironrdp_futures::connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut network_client,
        server_name,
        server_public_key,
        kerberos_config,
    )
    .await?;

    Ok((connection_result, framed))
}

/// The read side of an established connection: the stream half and the bytes
/// already buffered past the last connection PDU, which belong to the active session.
struct SessionReader<S> {
    stream: ReadHalf<S>,
    leftover: BytesMut,
}

impl<S: futures_util::AsyncRead + Unpin> SessionReader<S> {
    fn into_framed(self) -> LocalFuturesFramed<ReadHalf<S>> {
        LocalFuturesFramed::new_with_leftover(self.stream, self.leftover)
    }
}

/// Splits the connected transport into the session reader and the writer half,
/// keeping any bytes already read past the last connection PDU (for example a
/// DRDYNVC capabilities request delivered in the same WebSocket message).
fn split_connected<S>(framed: LocalFuturesFramed<S>) -> (SessionReader<S>, WriteHalf<S>)
where
    S: futures_util::AsyncRead + futures_util::AsyncWrite,
{
    let (stream, leftover) = framed.into_inner();
    let (stream, writer) = futures_util::AsyncReadExt::split(stream);
    (SessionReader { stream, leftover }, writer)
}

struct RDCleanPathConnectParams {
    server_name: connector::ServerName,
    destination: String,
    proxy_auth_token: String,
    pcb: Option<String>,
    vmconnect: Option<String>,
    kerberos_config: Option<KerberosConfig>,
}

async fn connect_rdcleanpath<S, N>(
    framed: &mut ironrdp_futures::Framed<S>,
    connector: &mut ClientConnector,
    network_client: &mut N,
    params: RDCleanPathConnectParams,
) -> Result<(ironrdp_futures::Upgraded, Vec<u8>), IronError>
where
    S: ironrdp_futures::FramedRead + FramedWrite,
    N: ironrdp_futures::NetworkClient,
{
    use ironrdp::connector::Sequence as _;
    use x509_cert::der::Decode as _;

    #[derive(Clone, Copy, Debug)]
    struct RDCleanPathHint;

    const RDCLEANPATH_HINT: RDCleanPathHint = RDCleanPathHint;

    impl ironrdp::pdu::PduHint for RDCleanPathHint {
        fn find_size(&self, bytes: &[u8]) -> ironrdp::core::DecodeResult<Option<(bool, usize)>> {
            match ironrdp_rdcleanpath::RDCleanPathPdu::detect(bytes) {
                ironrdp_rdcleanpath::DetectionResult::Detected { total_length, .. } => Ok(Some((true, total_length))),
                ironrdp_rdcleanpath::DetectionResult::NotEnoughBytes => Ok(None),
                ironrdp_rdcleanpath::DetectionResult::Failed => Err(ironrdp::core::other_err!(
                    "RDCleanPathHint",
                    "detection failed (invalid PDU)"
                )),
            }
        }
    }

    let RDCleanPathConnectParams {
        server_name,
        destination,
        proxy_auth_token,
        pcb,
        vmconnect,
        kerberos_config,
    } = params;
    let request_vmconnect = vmconnect.is_some();

    let mut buf = WriteBuf::new();

    info!("Begin connection procedure");

    {
        let rdcleanpath_req = if let Some(pcb_payload) = vmconnect {
            ironrdp_rdcleanpath::RDCleanPathPdu::new_vmconnect_request(destination, proxy_auth_token, pcb_payload)
                .context("build VMConnect RDCleanPath request")?
        } else {
            let connector::ClientConnectorState::ConnectionInitiationSendRequest = connector.state else {
                return Err(anyhow::Error::msg("invalid connector state (send request)").into());
            };

            debug_assert!(connector.next_pdu_hint().is_none());

            let written = connector.step_no_input(&mut buf)?;
            let x224_pdu_len = written.size().expect("written size");
            debug_assert_eq!(x224_pdu_len, buf.filled_len());
            let x224_pdu = buf.filled().to_vec();
            ironrdp_rdcleanpath::RDCleanPathPdu::new_request(x224_pdu, destination, proxy_auth_token, pcb)
                .context("new RDCleanPath request")?
        };
        debug!(message = ?rdcleanpath_req, "Send RDCleanPath request");
        let rdcleanpath_req = rdcleanpath_req.to_der().context("encode RDCleanPath request")?;

        framed
            .write_all(&rdcleanpath_req)
            .await
            .context("couldn't write RDCleanPath request")?;
    }

    {
        let rdcleanpath_res = framed
            .read_by_hint(&RDCLEANPATH_HINT)
            .await
            .context("read RDCleanPath request")?;

        let rdcleanpath_res =
            ironrdp_rdcleanpath::RDCleanPathPdu::from_der(&rdcleanpath_res).context("decode RDCleanPath response")?;

        debug!(message = ?rdcleanpath_res, "Received RDCleanPath PDU");

        let (x224_connection_response, server_cert_chain) = match (
            request_vmconnect,
            rdcleanpath_res.into_message().context("invalid RDCleanPath PDU")?,
        ) {
            (_, ironrdp_rdcleanpath::RDCleanPathMessage::Request { .. })
            | (_, ironrdp_rdcleanpath::RDCleanPathMessage::VmConnectRequest { .. }) => {
                return Err(anyhow::Error::msg("received an unexpected RDCleanPath type (request)").into());
            }
            (
                false,
                ironrdp_rdcleanpath::RDCleanPathMessage::Response {
                    x224_connection_response,
                    server_cert_chain,
                    server_addr: _,
                },
            ) => (Some(x224_connection_response), server_cert_chain),
            (
                true,
                ironrdp_rdcleanpath::RDCleanPathMessage::VmConnectResponse {
                    server_cert_chain,
                    server_addr: _,
                },
            ) => (None, server_cert_chain),
            (true, ironrdp_rdcleanpath::RDCleanPathMessage::Response { .. }) => {
                return Err(
                    anyhow::Error::msg("response from RDCleanPath includes X.224 for a VMConnect request").into(),
                );
            }
            (false, ironrdp_rdcleanpath::RDCleanPathMessage::VmConnectResponse { .. }) => {
                return Err(
                    anyhow::Error::msg("response from RDCleanPath is missing X.224 for an ordinary request").into(),
                );
            }
            (_, ironrdp_rdcleanpath::RDCleanPathMessage::GeneralErr(error)) => {
                let details = iron_remote_desktop::RDCleanPathDetails::new(
                    error.http_status_code,
                    error.wsa_last_error,
                    error.tls_alert_code,
                );
                return Err(
                    IronError::from(anyhow::Error::new(error).context("received an RDCleanPath error"))
                        .with_kind(IronErrorKind::RDCleanPath)
                        .with_rdcleanpath_details(details),
                );
            }
            (
                _,
                ironrdp_rdcleanpath::RDCleanPathMessage::NegotiationErr {
                    x224_connection_response,
                },
            ) => {
                if let Ok(x224_confirm) = ironrdp_core::decode::<
                    ironrdp::pdu::x224::X224<ironrdp::pdu::nego::ConnectionConfirm>,
                >(&x224_connection_response)
                {
                    if let ironrdp::pdu::nego::ConnectionConfirm::Failure { code } = x224_confirm.0 {
                        let negotiation_failure = connector::NegotiationFailure::from(code);
                        return Err(IronError::from(
                            anyhow::Error::new(negotiation_failure).context("RDP negotiation failed"),
                        )
                        .with_kind(IronErrorKind::NegotiationFailure));
                    }
                }

                return Err(
                    IronError::from(anyhow::Error::msg("received an RDCleanPath negotiation error"))
                        .with_kind(IronErrorKind::RDCleanPath),
                );
            }
        };

        let server_cert = server_cert_chain
            .into_iter()
            .next()
            .context("server cert chain missing from rdcleanpath response")?;

        let cert = x509_cert::Certificate::from_der(server_cert.as_bytes())
            .context("failed to decode x509 certificate sent by proxy")?;

        let server_public_key = cert
            .tbs_certificate()
            .subject_public_key_info()
            .subject_public_key
            .as_bytes()
            .context("subject public key BIT STRING is not aligned")?
            .to_owned();

        let upgraded = match x224_connection_response {
            Some(x224_connection_response) => {
                let connector::ClientConnectorState::ConnectionInitiationWaitConfirm { .. } = connector.state else {
                    return Err(anyhow::Error::msg("invalid connector state (wait confirm)").into());
                };

                debug_assert!(connector.next_pdu_hint().is_some());

                buf.clear();
                let written = connector.step(x224_connection_response.as_bytes(), None, &mut buf)?;
                debug_assert!(written.is_nothing());

                let should_upgrade = ironrdp_futures::skip_connect_begin(connector);
                ironrdp_futures::mark_as_upgraded(should_upgrade, connector)
            }
            None => ironrdp_vmconnect::connect_front(
                ironrdp_vmconnect::pcb_sent_via_proxy(),
                framed,
                connector,
                network_client,
                server_name,
                &server_public_key,
                kerberos_config,
            )
            .await
            .context("connect Hyper-V front over RDCleanPath")?,
        };

        Ok((upgraded, server_public_key))
    }
}

#[expect(clippy::as_conversions, clippy::cast_sign_loss, clippy::cast_possible_truncation)]
fn f64_to_u16_saturating_cast(value: f64) -> u16 {
    value as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test helpers
    fn create_test_input_channel() -> (
        mpsc::UnboundedSender<RdpInputEvent>,
        mpsc::UnboundedReceiver<RdpInputEvent>,
    ) {
        mpsc::unbounded()
    }

    #[test]
    fn printer_driver_defaults_to_postscript_when_macos_version_is_unknown() {
        assert_eq!(
            printer_driver_name_for_macos_major_version(None),
            DEFAULT_PRINTER_DRIVER_NAME
        );
    }

    #[test]
    fn printer_driver_uses_pdf_for_macos_14_and_newer() {
        assert_eq!(
            printer_driver_name_for_macos_major_version(Some(13)),
            DEFAULT_PRINTER_DRIVER_NAME
        );
        assert_eq!(
            printer_driver_name_for_macos_major_version(Some(14)),
            MICROSOFT_PRINT_TO_PDF_DRIVER_NAME
        );
        assert_eq!(
            printer_driver_name_for_macos_major_version(Some(15)),
            MICROSOFT_PRINT_TO_PDF_DRIVER_NAME
        );
    }

    #[test]
    fn macos_major_version_is_parsed_from_user_agent() {
        assert_eq!(
            macos_major_version_from_user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 14_6_1) AppleWebKit/605.1.15"),
            Some(14)
        );
        assert_eq!(
            macos_major_version_from_user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36"),
            Some(10)
        );
        assert_eq!(
            macos_major_version_from_user_agent("Mozilla/5.0 (Windows NT 10.0)"),
            None
        );
    }

    #[test]
    fn test_request_file_contents_parameter_marshalling() {
        let (tx, mut rx) = create_test_input_channel();

        // Send request with various parameters
        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id: 123,
                index: 5,
                flags: FileContentsFlags::RANGE,
                position: 1024,
                size: 4096,
                clip_data_id: Some(42),
            },
        ))
        .unwrap();

        // Verify message parameters
        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id,
                index,
                flags,
                position,
                size,
                clip_data_id,
            })) => {
                assert_eq!(stream_id, 123);
                assert_eq!(index, 5);
                assert_eq!(flags, FileContentsFlags::RANGE);
                assert_eq!(position, 1024);
                assert_eq!(size, 4096);
                assert_eq!(clip_data_id, Some(42));
            }
            _ => panic!("Expected FileContentsRequestSend with correct parameters"),
        }
    }

    #[test]
    fn test_request_file_contents_size_flag() {
        let (tx, mut rx) = create_test_input_channel();

        // Send SIZE request
        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id: 1,
                index: 0,
                flags: FileContentsFlags::SIZE,
                position: 0,
                size: 8,
                clip_data_id: Some(1),
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsRequestSend {
                flags, ..
            })) => {
                assert_eq!(flags, FileContentsFlags::SIZE);
            }
            _ => panic!("Expected SIZE request"),
        }
    }

    #[test]
    fn test_request_file_contents_without_clip_data_id() {
        let (tx, mut rx) = create_test_input_channel();

        // Send request without clip_data_id
        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id: 10,
                index: 0,
                flags: FileContentsFlags::RANGE,
                position: 0,
                size: 1024,
                clip_data_id: None,
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsRequestSend {
                clip_data_id,
                ..
            })) => {
                assert_eq!(clip_data_id, None);
            }
            _ => panic!("Expected request without clip_data_id"),
        }
    }

    #[test]
    fn test_submit_file_contents_success_response() {
        let (tx, mut rx) = create_test_input_channel();

        let data = vec![1, 2, 3, 4, 5];
        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsResponseSend {
                stream_id: 42,
                is_error: false,
                data: data.clone(),
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsResponseSend {
                stream_id,
                is_error,
                data: received_data,
            })) => {
                assert_eq!(stream_id, 42);
                assert!(!is_error);
                assert_eq!(received_data, data);
            }
            _ => panic!("Expected FileContentsResponseSend success"),
        }
    }

    #[test]
    fn test_submit_file_contents_error_response() {
        let (tx, mut rx) = create_test_input_channel();

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsResponseSend {
                stream_id: 99,
                is_error: true,
                data: vec![],
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsResponseSend {
                is_error,
                ..
            })) => {
                assert!(is_error);
            }
            _ => panic!("Expected error response"),
        }
    }

    #[test]
    fn test_submit_file_contents_size_response() {
        let (tx, mut rx) = create_test_input_channel();

        // 8-byte size response (little-endian)
        let size_data = vec![0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]; // 4096 bytes

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsResponseSend {
                stream_id: 1,
                is_error: false,
                data: size_data.clone(),
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsResponseSend {
                data, ..
            })) => {
                assert_eq!(data.len(), 8);
                assert_eq!(data, size_data);
            }
            _ => panic!("Expected size response"),
        }
    }

    #[test]
    fn test_initiate_file_copy_message() {
        let (tx, mut rx) = create_test_input_channel();

        let files = vec![
            FileMetadata {
                name: "file1.txt".to_owned(),
                path: None,
                size: 1024,
                last_modified: 1_700_000_000_000,
                is_directory: false,
            },
            FileMetadata {
                name: "file2.pdf".to_owned(),
                path: Some("docs".to_owned()),
                size: 2048,
                last_modified: 1_700_000_001_000,
                is_directory: false,
            },
        ];

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::InitiateFileCopy { files },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::InitiateFileCopy {
                files: received_files,
            })) => {
                assert_eq!(received_files.len(), 2);
                assert_eq!(received_files[0].name, "file1.txt");
                assert_eq!(received_files[0].path, None);
                assert_eq!(received_files[0].size, 1024);
                assert_eq!(received_files[1].name, "file2.pdf");
                assert_eq!(received_files[1].path, Some("docs".to_owned()));
                assert_eq!(received_files[1].size, 2048);
            }
            _ => panic!("Expected InitiateFileCopy message"),
        }
    }

    #[test]
    fn test_large_position_value_marshalling() {
        let (tx, mut rx) = create_test_input_channel();

        // Test with large position value (near u64 max)
        let large_position = u64::MAX - 1000;

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id: 1,
                index: 0,
                flags: FileContentsFlags::RANGE,
                position: large_position,
                size: 1024,
                clip_data_id: Some(1),
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsRequestSend {
                position,
                ..
            })) => {
                assert_eq!(position, large_position);
            }
            _ => panic!("Expected correct position marshalling"),
        }
    }

    #[test]
    fn test_zero_size_file() {
        let (tx, mut rx) = create_test_input_channel();

        let files = vec![FileMetadata {
            name: "empty.txt".to_owned(),
            path: None,
            size: 0,
            last_modified: 0,
            is_directory: false,
        }];

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::InitiateFileCopy { files },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::InitiateFileCopy {
                files: received_files,
            })) => {
                assert_eq!(received_files[0].size, 0);
            }
            _ => panic!("Expected zero-size file"),
        }
    }

    #[test]
    fn test_file_with_special_characters_in_name() {
        let (tx, mut rx) = create_test_input_channel();

        let files = vec![FileMetadata {
            name: "test file (1) [copy].txt".to_owned(),
            path: None,
            size: 100,
            last_modified: 0,
            is_directory: false,
        }];

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::InitiateFileCopy { files },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::InitiateFileCopy {
                files: received_files,
            })) => {
                assert_eq!(received_files[0].name, "test file (1) [copy].txt");
            }
            _ => panic!("Expected file with special characters"),
        }
    }

    #[test]
    fn test_empty_file_list() {
        let (tx, mut rx) = create_test_input_channel();

        let files: Vec<FileMetadata> = vec![];

        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::InitiateFileCopy { files },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::InitiateFileCopy {
                files: received_files,
            })) => {
                assert!(received_files.is_empty());
            }
            _ => panic!("Expected empty file list"),
        }
    }

    #[test]
    fn test_flags_bits_conversion() {
        let (tx, mut rx) = create_test_input_channel();

        // Test SIZE flag (0x1)
        let size_flags = FileContentsFlags::SIZE;
        assert_eq!(size_flags.bits(), 0x1);

        // Test DATA flag (0x2)
        let data_flags = FileContentsFlags::RANGE;
        assert_eq!(data_flags.bits(), 0x2);

        // Test that flags convert correctly through the channel
        tx.unbounded_send(RdpInputEvent::ClipboardBackend(
            WasmClipboardBackendMessage::FileContentsRequestSend {
                stream_id: 1,
                index: 0,
                flags: FileContentsFlags::from_bits_truncate(0x1),
                position: 0,
                size: 8,
                clip_data_id: None,
            },
        ))
        .unwrap();

        match rx.try_recv() {
            Ok(RdpInputEvent::ClipboardBackend(WasmClipboardBackendMessage::FileContentsRequestSend {
                flags, ..
            })) => {
                assert_eq!(flags.bits(), 0x1);
            }
            _ => panic!("Expected correct flags conversion"),
        }
    }

    const USER_CHANNEL_ID: u16 = 1007;
    const IO_CHANNEL_ID: u16 = 1003;
    const DRDYNVC_CHANNEL_ID: u16 = 1004;

    fn server_font_map_frame() -> Vec<u8> {
        use ironrdp_pdu::rdp::headers::{
            CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
        };

        let share_control = ShareControlHeader {
            share_id: 0,
            pdu_source: IO_CHANNEL_ID,
            share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
                share_data_pdu: ShareDataPdu::FontMap(ironrdp_pdu::rdp::finalization_messages::FontPdu::default()),
                stream_priority: StreamPriority::Undefined,
                compression_flags: CompressionFlags::empty(),
                compression_type: ironrdp_pdu::rdp::client_info::CompressionType::K8,
            }),
        };
        let pdu = ironrdp_pdu::mcs::SendDataIndication {
            initiator_id: USER_CHANNEL_ID,
            channel_id: IO_CHANNEL_ID,
            user_data: Cow::Owned(ironrdp_core::encode_vec(&share_control).unwrap()),
        };
        ironrdp_core::encode_vec(&ironrdp_pdu::x224::X224(pdu)).unwrap()
    }

    fn server_drdynvc_capabilities_frame() -> Vec<u8> {
        let mut drdynvc = ironrdp_svc::StaticVirtualChannel::new(ironrdp::dvc::DrdynvcServer::new());
        let messages = drdynvc.start().unwrap();
        ironrdp_svc::server_encode_svc_messages(messages, DRDYNVC_CHANNEL_ID, USER_CHANNEL_ID).unwrap()
    }

    #[test]
    fn bytes_buffered_after_the_last_connection_pdu_reach_the_session() {
        let font_map = server_font_map_frame();
        let caps_request = server_drdynvc_capabilities_frame();
        let mut one_message = font_map.clone();
        one_message.extend_from_slice(&caps_request);

        let mut connection_framed = LocalFuturesFramed::new(futures_util::io::Cursor::new(one_message));
        let (_, last_connection_pdu) = connection_framed
            .read_pdu()
            .now_or_never()
            .expect("cursor reads complete immediately")
            .unwrap();
        assert_eq!(last_connection_pdu.as_ref(), font_map.as_slice());
        assert_eq!(connection_framed.peek(), caps_request.as_slice());

        let (rdp_reader, _rdp_writer) = split_connected(connection_framed);
        let mut session_framed = rdp_reader.into_framed();
        let (_, frame) = session_framed
            .read_pdu()
            .now_or_never()
            .expect("cursor reads complete immediately")
            .unwrap();
        assert_eq!(frame.as_ref(), caps_request.as_slice());

        let indication = ironrdp_pdu::mcs::decode_send_data_indication(&frame).unwrap();
        assert_eq!(indication.channel_id, DRDYNVC_CHANNEL_ID);
        let mut drdynvc = ironrdp_svc::StaticVirtualChannel::new(DrdynvcClient::new());
        let responses = drdynvc.process(indication.user_data).unwrap();
        assert_eq!(responses.len(), 1, "the DVC client answers the capabilities request");
    }

    #[test]
    fn the_session_reader_stream_alone_holds_none_of_the_buffered_bytes() {
        let mut one_message = server_font_map_frame();
        one_message.extend_from_slice(&server_drdynvc_capabilities_frame());

        let mut connection_framed = LocalFuturesFramed::new(futures_util::io::Cursor::new(one_message));
        connection_framed
            .read_pdu()
            .now_or_never()
            .expect("cursor reads complete immediately")
            .unwrap();

        let (rdp_reader, _rdp_writer) = split_connected(connection_framed);
        let mut without_leftover = LocalFuturesFramed::new(rdp_reader.stream);
        let error = without_leftover
            .read_pdu()
            .now_or_never()
            .expect("cursor reads complete immediately")
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }
}
