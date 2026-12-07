use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp_dvc::{DvcEncode, DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_pdu::PduResult;
use tokio::sync::mpsc;

use crate::ServerEventSender;
use crate::error::{ServerError, ServerErrorExt as _, ServerResult};
use crate::server::ServerEvent;

/// Creates the processor of an application-defined dynamic virtual channel for each accepted connection.
///
/// Register factories on the builder ([`RdpServer::builder`](crate::RdpServer::builder)) with
/// `with_dvc_factory`. The server opens the channel, under the processor's
/// [`channel_name`](DvcProcessor::channel_name), once the client answers the DRDYNVC capabilities;
/// client data reaches [`DvcProcessor::process`], and the messages it returns are sent back.
/// Unsolicited data is pushed with a [`DvcServerHandle`].
///
/// Channel names must be unique among the server's dynamic channels.
pub trait DvcServerFactory: ServerEventSender + Send {
    fn build_dvc_processor(&self) -> Box<dyn DvcServerProcessor>;
}

#[derive(Debug)]
pub enum DvcServerMessage {
    /// Sends `payload` as one message on the dynamic channel named `channel_name`.
    Send { channel_name: String, payload: Vec<u8> },
}

impl core::fmt::Display for DvcServerMessage {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Send { channel_name, payload } => write!(f, "Send({channel_name}, size={})", payload.len()),
        }
    }
}

/// Cloneable handle that pushes unsolicited messages on one application-defined dynamic channel
/// while [`RdpServer::run`](crate::RdpServer::run) owns the server.
///
/// A message pushed while the channel is not open (before the client accepts it, or with no
/// client connected) is dropped with a warning: send initial state from [`DvcProcessor::start`].
#[derive(Debug, Clone)]
pub struct DvcServerHandle {
    sender: mpsc::UnboundedSender<ServerEvent>,
    channel_name: String,
}

impl DvcServerHandle {
    pub fn new(sender: mpsc::UnboundedSender<ServerEvent>, channel_name: impl Into<String>) -> Self {
        Self {
            sender,
            channel_name: channel_name.into(),
        }
    }

    pub fn channel_name(&self) -> &str {
        &self.channel_name
    }

    /// Queues `payload` as one dynamic channel message; the DVC layer fragments it as needed.
    pub fn send(&self, payload: Vec<u8>) -> ServerResult<()> {
        self.sender
            .send(ServerEvent::Dvc(DvcServerMessage::Send {
                channel_name: self.channel_name.clone(),
                payload,
            }))
            .map_err(|_error| ServerError::channel("send dynamic channel event"))
    }
}

/// Registers a boxed processor with `DrdynvcServer`, which takes processors by value.
pub(crate) struct BoxedDvcServer(pub(crate) Box<dyn DvcServerProcessor>);

impl_as_any!(BoxedDvcServer);

impl DvcProcessor for BoxedDvcServer {
    fn channel_name(&self) -> &str {
        self.0.channel_name()
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.0.start(channel_id)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.0.process(channel_id, payload)
    }

    fn close(&mut self, channel_id: u32) {
        self.0.close(channel_id)
    }
}

impl DvcServerProcessor for BoxedDvcServer {}

/// Raw bytes sent as one dynamic channel message.
pub(crate) struct RawDvcPayload(pub(crate) Vec<u8>);

impl Encode for RawDvcPayload {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RawDvcPayload"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for RawDvcPayload {}
