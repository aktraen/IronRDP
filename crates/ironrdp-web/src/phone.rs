//! Phone sessions: touch input over MS-RDPEI and the `AKTPHONE` dynamic channel.
//!
//! Everything here is opt-in: a session only attaches these channels, and only accepts the
//! `touch_frame` and `phone_send` operations, when the `phone` extension is set.
//!
//! `AKTPHONE` is a transport: one `phone_send` payload is one DVC message, and each DVC message the
//! server sends reaches `phone_message_callback` as one `Uint8Array`. The DVC layer fragments and
//! reassembles; this module never looks inside a message.

use core::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use ironrdp::dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp::rdpei::pdu::{TouchContact, TouchContactFlags, TouchEventPdu, TouchFrame};
use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp_pdu::PduResult;
use ironrdp_svc::{ChannelFlags, SvcMessage};

pub(crate) const PHONE_CHANNEL_NAME: &str = "AKTPHONE";
/// Largest `phone_send` payload.
pub(crate) const MAX_PHONE_MESSAGE_SIZE: usize = 1024 * 1024;
/// Contacts per touch frame; the RDPEI client announces the same maximum.
pub(crate) const MAX_TOUCH_CONTACTS: usize = 10;
const MAX_TOUCH_CONTACT_ID: f64 = 255.0;
const MIN_TOUCH_COORDINATE: f64 = -32768.0;
const MAX_TOUCH_COORDINATE: f64 = 32767.0;
/// Server messages kept between two session loop iterations before the oldest are dropped.
const MAX_QUEUED_MESSAGES: usize = 256;

/// Client end of the `AKTPHONE` dynamic channel: queues what the server sends for the session loop.
#[derive(Debug, Default)]
pub(crate) struct PhoneChannelClient {
    received: VecDeque<Vec<u8>>,
}

impl_as_any!(PhoneChannelClient);

impl PhoneChannelClient {
    pub(crate) fn take_received(&mut self) -> Vec<Vec<u8>> {
        self.received.drain(..).collect()
    }
}

impl DvcProcessor for PhoneChannelClient {
    fn channel_name(&self) -> &str {
        PHONE_CHANNEL_NAME
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        if self.received.len() == MAX_QUEUED_MESSAGES {
            tracing::warn!("Phone message queue full, dropping the oldest message");
            self.received.pop_front();
        }
        self.received.push_back(payload.to_vec());
        Ok(Vec::new())
    }
}

impl DvcClientProcessor for PhoneChannelClient {}

/// Raw bytes sent as one `AKTPHONE` message.
struct PhoneMessage(Vec<u8>);

impl Encode for PhoneMessage {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "AktPhoneMessage"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for PhoneMessage {}

/// Encodes `payload` as one message on the open `AKTPHONE` channel `channel_id`.
pub(crate) fn encode_phone_message(channel_id: u32, payload: Vec<u8>) -> EncodeResult<Vec<SvcMessage>> {
    encode_dvc_messages(channel_id, vec![Box::new(PhoneMessage(payload))], ChannelFlags::empty())
}

/// What the `touch_frame` and `phone_send` operations may do, refreshed by the session loop.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PhoneShared {
    pub(crate) channel_open: bool,
    pub(crate) touch_ready: bool,
}

/// A touch contact as given to `touch_frame`, before validation.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TouchInput {
    pub(crate) id: f64,
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) state: String,
}

fn phone_off() -> String {
    "the phone is not enabled for this session".to_owned()
}

fn contact_flags(state: &str) -> Result<TouchContactFlags, String> {
    match state {
        "down" => Ok(TouchContactFlags::DOWN | TouchContactFlags::INRANGE | TouchContactFlags::INCONTACT),
        "move" => Ok(TouchContactFlags::UPDATE | TouchContactFlags::INRANGE | TouchContactFlags::INCONTACT),
        "up" => Ok(TouchContactFlags::UP),
        "cancel" => Ok(TouchContactFlags::UP | TouchContactFlags::CANCELED),
        other => Err(format!("unknown touch state: {other}")),
    }
}

fn integer_in(name: &str, value: f64, min: f64, max: f64) -> Result<f64, String> {
    if value.is_finite() && value.fract() == 0.0 && min <= value && value <= max {
        Ok(value)
    } else {
        Err(format!("{name} must be an integer in {min}..{max}"))
    }
}

/// Builds the RDPEI touch event for one frame of contacts (each id at most once).
pub(crate) fn touch_event(contacts: &[TouchInput]) -> Result<TouchEventPdu, String> {
    if contacts.is_empty() || MAX_TOUCH_CONTACTS < contacts.len() {
        return Err(format!("a touch frame holds 1 to {MAX_TOUCH_CONTACTS} contacts"));
    }
    let mut frame = Vec::with_capacity(contacts.len());
    for contact in contacts {
        let id = integer_in("contact id", contact.id, 0.0, MAX_TOUCH_CONTACT_ID)?;
        let x = integer_in("x", contact.x, MIN_TOUCH_COORDINATE, MAX_TOUCH_COORDINATE)?;
        let y = integer_in("y", contact.y, MIN_TOUCH_COORDINATE, MAX_TOUCH_COORDINATE)?;
        let flags = contact_flags(&contact.state)?;
        #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let id = id as u8;
        if frame.iter().any(|existing: &TouchContact| existing.contact_id == id) {
            return Err(format!("contact id {id} appears twice in one touch frame"));
        }
        #[expect(clippy::as_conversions, clippy::cast_possible_truncation)]
        frame.push(TouchContact::new(id, x as i32, y as i32, flags));
    }
    Ok(TouchEventPdu::new(0, vec![TouchFrame::new(0, frame)]))
}

/// Admits a `touch_frame`: an error when the phone is off or the frame is invalid, `None` when the
/// input channel is not ready yet (the frame is dropped), else the event to send.
pub(crate) fn admit_touch(
    shared: Option<&PhoneShared>,
    contacts: &[TouchInput],
) -> Result<Option<TouchEventPdu>, String> {
    let shared = shared.ok_or_else(phone_off)?;
    let event = touch_event(contacts)?;
    Ok(shared.touch_ready.then_some(event))
}

/// Admits a `phone_send`: an error when the phone is off or the payload is empty or too large,
/// `false` when the channel is not open yet (nothing is sent).
pub(crate) fn admit_send(shared: Option<&PhoneShared>, payload: &[u8]) -> Result<bool, String> {
    let shared = shared.ok_or_else(phone_off)?;
    if payload.is_empty() || MAX_PHONE_MESSAGE_SIZE < payload.len() {
        return Err(format!("a phone message holds 1 to {MAX_PHONE_MESSAGE_SIZE} bytes"));
    }
    Ok(shared.channel_open)
}

/// Receives each message the server sends on `AKTPHONE`.
pub(crate) trait PhoneSink {
    fn message(&self, payload: &[u8]);
}

/// The phone side of a running session.
pub(crate) struct WebPhone<S> {
    sink: S,
    shared: Rc<RefCell<PhoneShared>>,
}

impl<S: PhoneSink> WebPhone<S> {
    pub(crate) fn new(sink: S, shared: Rc<RefCell<PhoneShared>>) -> Self {
        Self { sink, shared }
    }

    /// Called after each session loop iteration with the open `AKTPHONE` channel, if any.
    pub(crate) fn sync(&mut self, channel: Option<&mut PhoneChannelClient>, touch_ready: bool) {
        *self.shared.borrow_mut() = PhoneShared {
            channel_open: channel.is_some(),
            touch_ready,
        };
        if let Some(channel) = channel {
            for message in channel.take_received() {
                self.sink.message(&message);
            }
        }
    }
}

pub(crate) mod js {
    use js_sys::{Function, Uint8Array};
    use tracing::error;
    use wasm_bindgen::{JsCast as _, JsValue};

    use super::PhoneSink;

    /// Calls `phone_message_callback(Uint8Array)` in a microtask, after the session loop releases its borrows.
    pub(crate) struct JsPhoneSink {
        pub(crate) callback: Option<Function>,
    }

    impl PhoneSink for JsPhoneSink {
        fn message(&self, payload: &[u8]) {
            let Some(callback) = self.callback.clone() else {
                return;
            };
            let argument = JsValue::from(Uint8Array::from(payload));
            let deferred = wasm_bindgen::closure::Closure::once_into_js(move || {
                if let Err(error) = callback.call1(&JsValue::NULL, &argument) {
                    error!(?error, "Phone message callback failed");
                }
            });
            crate::session::queue_microtask(deferred.unchecked_ref());
        }
    }
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;
    use std::rc::Rc;

    use ironrdp::dvc::DrdynvcClient;
    use ironrdp::dvc::pdu::{
        CapabilitiesRequestPdu, CapsVersion, CreateRequestPdu, DataPdu, DrdynvcClientPdu, DrdynvcDataPdu,
        DrdynvcServerPdu,
    };
    use ironrdp::rdpei::pdu::{RdpeiPdu, TouchContactFlags};
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_svc::SvcProcessor as _;

    use super::{
        MAX_PHONE_MESSAGE_SIZE, PHONE_CHANNEL_NAME, PhoneChannelClient, PhoneShared, PhoneSink, TouchInput, WebPhone,
        admit_send, admit_touch, encode_phone_message, touch_event,
    };

    #[derive(Default)]
    struct RecordingSink {
        messages: RefCell<Vec<Vec<u8>>>,
    }

    impl PhoneSink for Rc<RecordingSink> {
        fn message(&self, payload: &[u8]) {
            self.messages.borrow_mut().push(payload.to_vec());
        }
    }

    fn contact(id: f64, x: f64, y: f64, state: &str) -> TouchInput {
        TouchInput {
            id,
            x,
            y,
            state: state.to_owned(),
        }
    }

    const READY: PhoneShared = PhoneShared {
        channel_open: true,
        touch_ready: true,
    };

    #[test]
    fn a_touch_frame_encodes_its_contacts() {
        let event = touch_event(&[
            contact(0.0, 100.0, 200.0, "down"),
            contact(1.0, 719.0, 1599.0, "move"),
            contact(2.0, -5.0, 0.0, "up"),
            contact(3.0, 10.0, 20.0, "cancel"),
        ])
        .unwrap();

        let decoded = decode::<RdpeiPdu>(&encode_vec(&RdpeiPdu::Touch(event)).unwrap()).unwrap();
        let RdpeiPdu::Touch(decoded) = decoded else {
            panic!("expected a touch event, got {decoded:?}");
        };
        assert_eq!(decoded.frames.len(), 1);
        let contacts: Vec<_> = decoded.frames[0]
            .contacts
            .iter()
            .map(|contact| (contact.contact_id, contact.x, contact.y, contact.contact_flags))
            .collect();
        let in_contact = TouchContactFlags::INRANGE | TouchContactFlags::INCONTACT;
        assert_eq!(
            contacts,
            [
                (0, 100, 200, TouchContactFlags::DOWN | in_contact),
                (1, 719, 1599, TouchContactFlags::UPDATE | in_contact),
                (2, -5, 0, TouchContactFlags::UP),
                (3, 10, 20, TouchContactFlags::UP | TouchContactFlags::CANCELED),
            ]
        );
    }

    #[test]
    fn invalid_touch_frames_are_refused() {
        assert!(touch_event(&[]).is_err());
        let eleven: Vec<_> = (0..11).map(|id| contact(f64::from(id), 0.0, 0.0, "down")).collect();
        assert!(touch_event(&eleven).is_err());
        assert!(touch_event(&[contact(256.0, 0.0, 0.0, "down")]).is_err());
        assert!(touch_event(&[contact(-1.0, 0.0, 0.0, "down")]).is_err());
        assert!(touch_event(&[contact(0.5, 0.0, 0.0, "down")]).is_err());
        assert!(touch_event(&[contact(0.0, f64::NAN, 0.0, "down")]).is_err());
        assert!(touch_event(&[contact(0.0, 0.0, 40000.0, "down")]).is_err());
        assert!(touch_event(&[contact(0.0, 0.0, 0.0, "hover")]).is_err());
        assert!(touch_event(&[contact(4.0, 0.0, 0.0, "down"), contact(4.0, 1.0, 1.0, "move")]).is_err());
    }

    #[test]
    fn the_ops_throw_when_the_phone_is_off() {
        let frame = [contact(0.0, 1.0, 1.0, "down")];
        assert!(admit_touch(None, &frame).unwrap_err().contains("not enabled"));
        assert!(admit_send(None, b"x").unwrap_err().contains("not enabled"));
    }

    #[test]
    fn the_ops_wait_for_their_channels() {
        let frame = [contact(0.0, 1.0, 1.0, "down")];
        let closed = PhoneShared::default();
        assert_eq!(admit_touch(Some(&closed), &frame), Ok(None));
        assert_eq!(admit_send(Some(&closed), b"x"), Ok(false));
        assert!(admit_touch(Some(&READY), &frame).unwrap().is_some());
        assert_eq!(admit_send(Some(&READY), b"x"), Ok(true));
        assert!(admit_send(Some(&READY), b"").is_err());
        assert!(admit_send(Some(&READY), &vec![0; MAX_PHONE_MESSAGE_SIZE + 1]).is_err());
    }

    #[test]
    fn a_phone_message_is_one_dvc_message() {
        let payload: Vec<u8> = (0..4000u32).map(|index| index.to_le_bytes()[0]).collect();
        let mut reassembled = Vec::new();
        for message in encode_phone_message(7, payload.clone()).unwrap() {
            let pdu = decode::<DrdynvcClientPdu>(&message.encode_unframed_pdu().unwrap()).unwrap();
            let DrdynvcClientPdu::Data(data) = pdu else {
                panic!("expected DVC data, got {pdu:?}");
            };
            assert_eq!(data.channel_id(), 7);
            match data {
                DrdynvcDataPdu::DataFirst(first) => reassembled.extend_from_slice(first.data()),
                DrdynvcDataPdu::Data(next) => reassembled.extend_from_slice(next.data()),
                other => panic!("unexpected DVC data PDU: {other:?}"),
            }
        }
        assert_eq!(reassembled, payload);
    }

    fn server_pdu(pdu: DrdynvcServerPdu) -> Vec<u8> {
        encode_vec(&pdu).unwrap()
    }

    #[test]
    fn a_server_message_reaches_the_callback() {
        let mut drdynvc = DrdynvcClient::new().with_dynamic_channel(PhoneChannelClient::default());
        let sink = Rc::new(RecordingSink::default());
        let shared = Rc::new(RefCell::new(PhoneShared::default()));
        let mut phone = WebPhone::new(Rc::clone(&sink), Rc::clone(&shared));

        phone.sync(
            drdynvc
                .get_dvc_mut::<PhoneChannelClient>()
                .as_mut()
                .map(|dvc| dvc.processor_mut()),
            false,
        );
        assert_eq!(*shared.borrow(), PhoneShared::default());

        drdynvc
            .process(&server_pdu(DrdynvcServerPdu::Capabilities(
                CapabilitiesRequestPdu::new(CapsVersion::V2, None),
            )))
            .unwrap();
        drdynvc
            .process(&server_pdu(DrdynvcServerPdu::Create(CreateRequestPdu::new(
                3,
                PHONE_CHANNEL_NAME.to_owned(),
            ))))
            .unwrap();
        for message in [&b"{\"type\":\"state\"}"[..], &[0, 1, 2]] {
            drdynvc
                .process(&server_pdu(DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
                    3,
                    message.to_vec(),
                )))))
                .unwrap();
        }

        phone.sync(
            drdynvc
                .get_dvc_mut::<PhoneChannelClient>()
                .as_mut()
                .map(|dvc| dvc.processor_mut()),
            true,
        );
        assert_eq!(
            *sink.messages.borrow(),
            [b"{\"type\":\"state\"}".to_vec(), vec![0, 1, 2]]
        );
        assert_eq!(*shared.borrow(), READY);

        phone.sync(
            drdynvc
                .get_dvc_mut::<PhoneChannelClient>()
                .as_mut()
                .map(|dvc| dvc.processor_mut()),
            true,
        );
        assert_eq!(sink.messages.borrow().len(), 2);
    }
}
