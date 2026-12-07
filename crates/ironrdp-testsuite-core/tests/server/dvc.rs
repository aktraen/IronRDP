use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ironrdp_core::impl_as_any;
use ironrdp_dvc::{DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_server::{DvcServerFactory, DvcServerHandle, DvcServerMessage, RdpServer, ServerEvent, ServerEventSender};
use tokio::sync::mpsc;

const CHANNEL_NAME: &str = "AKTTEST";

struct NoopDvc;

impl_as_any!(NoopDvc);

impl DvcProcessor for NoopDvc {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, _payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }
}

impl DvcServerProcessor for NoopDvc {}

struct RecordingFactory {
    built: Arc<AtomicUsize>,
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<ServerEvent>>>>,
}

impl ServerEventSender for RecordingFactory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
}

impl DvcServerFactory for RecordingFactory {
    fn build_dvc_processor(&self) -> Box<dyn DvcServerProcessor> {
        self.built.fetch_add(1, Ordering::Relaxed);
        Box::new(NoopDvc)
    }
}

/// The server hands its event sender to every factory when it is built, and builds one
/// processor per connection during channel setup, before the client sends anything.
#[tokio::test]
async fn dvc_factory_gets_the_sender_and_builds_a_processor_per_connection() {
    let built = Arc::new(AtomicUsize::new(0));
    let sender = Arc::new(Mutex::new(None));

    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_no_display()
        .with_dvc_factory(Box::new(RecordingFactory {
            built: Arc::clone(&built),
            sender: Arc::clone(&sender),
        }))
        .build();

    assert!(
        sender.lock().unwrap().is_some(),
        "the factory must receive the event sender"
    );
    assert_eq!(built.load(Ordering::Relaxed), 0);

    for expected in 1..=2 {
        let (client, server_side) = tokio::io::duplex(64);
        drop(client);
        let _ = server.run_connection(server_side).await;
        assert_eq!(built.load(Ordering::Relaxed), expected);
    }
}

#[test]
fn dvc_handle_queues_a_send_event_for_its_channel() {
    let (sender, mut receiver) = ServerEvent::create_channel();
    let handle = DvcServerHandle::new(sender, CHANNEL_NAME);
    assert_eq!(handle.channel_name(), CHANNEL_NAME);

    handle.send(vec![1, 2, 3]).unwrap();

    match receiver.try_recv().unwrap() {
        ServerEvent::Dvc(DvcServerMessage::Send { channel_name, payload }) => {
            assert_eq!(channel_name, CHANNEL_NAME);
            assert_eq!(payload, [1, 2, 3]);
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn dvc_handle_fails_once_the_server_is_gone() {
    let (sender, receiver) = ServerEvent::create_channel();
    drop(receiver);

    assert!(DvcServerHandle::new(sender, CHANNEL_NAME).send(vec![1]).is_err());
}

#[test]
fn server_dvc_handle_names_the_channel() {
    let server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_no_display()
        .build();

    assert_eq!(server.dvc_handle(CHANNEL_NAME).channel_name(), CHANNEL_NAME);
}
