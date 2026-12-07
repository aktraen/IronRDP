//! Application-defined dynamic virtual channels registered with `RdpServerBuilder::with_dvc_factory`.

use core::time::Duration;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ironrdp::core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp::dvc::{DrdynvcClient, DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp::echo::client::EchoClient;
use ironrdp::pdu::PduResult;
use ironrdp::server::{DvcServerFactory, DvcServerHandle, PixelFormat, ServerEvent, ServerEventSender};
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{ActiveStage, ActiveStageOutput};
use ironrdp::svc::ChannelFlags;
use ironrdp_async::{Framed, FramedWrite as _};
use ironrdp_tls::TlsStream;
use ironrdp_tokio::TokioStream;
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use super::e2e::{client_server_with_channels, default_client_config};

const CHANNEL_NAME: &str = "AKTTEST";
const DEADLINE: Duration = Duration::from_secs(10);

type TestFramed = Framed<TokioStream<TlsStream<TcpStream>>>;

struct Raw(Vec<u8>);

impl Encode for Raw {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "Raw"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for Raw {}

#[derive(Default)]
struct ChannelState {
    opened: bool,
    received: Vec<Vec<u8>>,
}

type SharedState = Arc<Mutex<ChannelState>>;

/// Records what it receives on both ends; the server end answers each message with `ack:<message>`.
struct RecordingDvc {
    state: SharedState,
    acknowledges: bool,
}

impl_as_any!(RecordingDvc);

impl DvcProcessor for RecordingDvc {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.state.lock().unwrap().opened = true;
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.state.lock().unwrap().received.push(payload.to_vec());
        if !self.acknowledges {
            return Ok(Vec::new());
        }
        let mut answer = b"ack:".to_vec();
        answer.extend_from_slice(payload);
        Ok(vec![Box::new(Raw(answer))])
    }
}

impl DvcServerProcessor for RecordingDvc {}
impl DvcClientProcessor for RecordingDvc {}

struct RecordingFactory {
    state: SharedState,
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<ServerEvent>>>>,
}

impl ServerEventSender for RecordingFactory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
}

impl DvcServerFactory for RecordingFactory {
    fn build_dvc_processor(&self) -> Box<dyn DvcServerProcessor> {
        Box::new(RecordingDvc {
            state: Arc::clone(&self.state),
            acknowledges: true,
        })
    }
}

/// Processes server frames until `done` holds, answering whatever the client stack answers.
async fn pump(stage: &mut ActiveStage, framed: &mut TestFramed, what: &str, mut done: impl FnMut() -> bool) {
    let mut image = DecodedImage::new(PixelFormat::RgbA32, 1024, 768);
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        let Ok(Ok((action, frame))) = tokio::time::timeout(Duration::from_millis(100), framed.read_pdu()).await else {
            continue;
        };
        for output in stage.process(&mut image, action, &frame).expect("stage process") {
            if let ActiveStageOutput::ResponseFrame(frame) = output {
                framed.write_all(&frame).await.expect("write response frame");
            }
        }
    }
}

#[tokio::test]
async fn custom_dvc_opens_and_carries_messages_both_ways() {
    let server_state = SharedState::default();
    let client_state = SharedState::default();
    let sender = Arc::new(Mutex::new(None));

    let factory = RecordingFactory {
        state: Arc::clone(&server_state),
        sender: Arc::clone(&sender),
    };
    let client_channel = RecordingDvc {
        state: Arc::clone(&client_state),
        acknowledges: false,
    };

    client_server_with_channels(
        default_client_config(),
        Vec::new(),
        vec![Box::new(factory)],
        |connector| connector.with_static_channel(DrdynvcClient::new().with_dynamic_channel(client_channel)),
        move |mut stage, _activation_factory, mut framed, display_tx, _echo_handle| async move {
            let _display_tx = display_tx;

            pump(&mut stage, &mut framed, "the channel to open", || {
                client_state.lock().unwrap().opened && server_state.lock().unwrap().opened
            })
            .await;

            let channel_id = stage
                .get_dvc::<RecordingDvc>()
                .expect("open client channel")
                .channel_id();
            let messages = ironrdp::dvc::encode_dvc_messages(
                channel_id,
                vec![Box::new(Raw(b"hello".to_vec()))],
                ChannelFlags::empty(),
            )
            .unwrap();
            let frame = stage.encode_dvc_messages(messages).unwrap();
            framed.write_all(&frame).await.unwrap();

            pump(&mut stage, &mut framed, "the server answer", || {
                !client_state.lock().unwrap().received.is_empty()
            })
            .await;
            assert_eq!(server_state.lock().unwrap().received, [b"hello".to_vec()]);
            assert_eq!(client_state.lock().unwrap().received, [b"ack:hello".to_vec()]);

            let pushed: Vec<u8> = (0..5000u32).map(|index| index.to_le_bytes()[0]).collect();
            let sender = sender.lock().unwrap().clone().expect("factory got the event sender");
            DvcServerHandle::new(sender, CHANNEL_NAME).send(pushed.clone()).unwrap();

            pump(&mut stage, &mut framed, "the server push", || {
                client_state.lock().unwrap().received.len() == 2
            })
            .await;
            assert_eq!(client_state.lock().unwrap().received[1], pushed);

            (stage, framed)
        },
    )
    .await
}

/// Without a factory the server offers only its own channels: the client's channel never opens,
/// and the stock ones (ECHO here) work as before.
#[tokio::test]
async fn server_without_dvc_factory_offers_no_custom_channel() {
    let client_state = SharedState::default();
    let client_channel = RecordingDvc {
        state: Arc::clone(&client_state),
        acknowledges: false,
    };

    client_server_with_channels(
        default_client_config(),
        Vec::new(),
        Vec::new(),
        |connector| {
            connector.with_static_channel(
                DrdynvcClient::new()
                    .with_dynamic_channel(EchoClient::new())
                    .with_dynamic_channel(client_channel),
            )
        },
        move |mut stage, _activation_factory, mut framed, display_tx, echo_handle| async move {
            let _display_tx = display_tx;
            let payload = b"custom dvc".to_vec();
            let mut measured = false;
            let deadline = Instant::now() + DEADLINE;

            while !measured {
                assert!(Instant::now() < deadline, "timed out waiting for an ECHO round trip");
                echo_handle.send_request(payload.clone()).unwrap();
                let mut polls = 0;
                pump(&mut stage, &mut framed, "an ECHO answer", || {
                    measured = echo_handle.take_measurements().iter().any(|m| m.payload == payload);
                    polls += 1;
                    measured || polls > 5
                })
                .await;
            }

            assert!(!client_state.lock().unwrap().opened);
            assert!(stage.get_dvc::<RecordingDvc>().is_none());

            (stage, framed)
        },
    )
    .await
}
