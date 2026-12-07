//! The `AKTPHONE` dynamic channel format, shared with the browser (`iron-remote-desktop-rdp/src/phone.ts`).
//!
//! One message = a `u32` little-endian header length `H` (2..=65536), `H` bytes of UTF-8 JSON with a
//! `type` string, then the raw body (empty unless the type carries data).

use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};

pub const CHANNEL_NAME: &str = "AKTPHONE";
pub const MIN_HEADER_LEN: usize = 2;
pub const MAX_HEADER_LEN: usize = 65536;

/// Splits one message into its JSON header and its body.
pub fn decode(message: &[u8]) -> anyhow::Result<(serde_json::Value, &[u8])> {
    let len_bytes: [u8; 4] = message
        .get(..4)
        .and_then(|b| b.try_into().ok())
        .context("message shorter than its length prefix")?;
    let header_len = usize::try_from(u32::from_le_bytes(len_bytes)).context("header length")?;
    ensure!(
        (MIN_HEADER_LEN..=MAX_HEADER_LEN).contains(&header_len),
        "header length {header_len} outside {MIN_HEADER_LEN}..={MAX_HEADER_LEN}"
    );
    let header = message
        .get(4..4 + header_len)
        .context("message shorter than its header")?;
    let body = message.get(4 + header_len..).unwrap_or_default();
    let header: serde_json::Value = serde_json::from_slice(header).context("header is not JSON")?;
    ensure!(
        header.get("type").is_some_and(serde_json::Value::is_string),
        "header has no `type` string"
    );
    Ok((header, body))
}

/// Builds one message from a header (serialized as JSON) and a body.
pub fn encode<H: Serialize>(header: &H, body: &[u8]) -> anyhow::Result<Vec<u8>> {
    let header = serde_json::to_vec(header).context("encode header")?;
    ensure!(
        (MIN_HEADER_LEN..=MAX_HEADER_LEN).contains(&header.len()),
        "header too large"
    );
    let len = u32::try_from(header.len()).context("header length")?;
    let mut out = Vec::with_capacity(4 + header.len() + body.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(body);
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyName {
    Back,
    Home,
    Recents,
    VolumeUp,
    VolumeDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyAction {
    #[default]
    Press,
    Down,
    Up,
}

/// A message from the browser to the phone.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Key {
        name: KeyName,
        #[serde(default)]
        action: KeyAction,
    },
    Rotate {
        rotation: u8,
    },
    /// The text is the header's `text`, else the UTF-8 body (`bytes` long when given); [`Self::parse`]
    /// always returns it in `text`.
    ClipboardSet {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<u64>,
    },
    /// Same text rules as [`Self::ClipboardSet`].
    Text {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<u64>,
    },
    ApkBegin {
        name: String,
        size: u64,
        sha256: String,
    },
    /// The chunk bytes are the message body.
    ApkChunk,
    ApkEnd,
    ProxyCheck,
}

impl ClientMessage {
    /// Parses a whole `AKTPHONE` message; the body is returned for the types that carry one.
    pub fn parse(message: &[u8]) -> anyhow::Result<(Self, &[u8])> {
        let (header, body) = decode(message)?;
        let kind = header
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut parsed: Self = serde_json::from_value(header).with_context(|| format!("bad `{kind}` message"))?;
        if let Self::Rotate { rotation } = parsed
            && rotation > 3
        {
            bail!("rotation {rotation} outside 0..=3");
        }
        if let Self::ClipboardSet { text, bytes } | Self::Text { text, bytes } = &mut parsed
            && text.is_none()
        {
            *text = Some(body_text(body, *bytes).with_context(|| format!("bad `{kind}` body"))?);
            *bytes = None;
        }
        Ok((parsed, body))
    }

    /// The text of a `clipboard_set` or `text` message after [`Self::parse`].
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::ClipboardSet { text, .. } | Self::Text { text, .. } => text.as_deref(),
            _ => None,
        }
    }

    pub fn encode(&self, body: &[u8]) -> anyhow::Result<Vec<u8>> {
        encode(self, body)
    }
}

fn body_text(body: &[u8], bytes: Option<u64>) -> anyhow::Result<String> {
    let text = match bytes {
        Some(n) => {
            let n = usize::try_from(n).context("bytes")?;
            body.get(..n)
                .with_context(|| format!("body has {} bytes, header says {n}", body.len()))?
        }
        None => body,
    };
    Ok(core::str::from_utf8(text).context("body is not UTF-8")?.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
pub struct ProxyState {
    pub mode: String,
    pub linked: bool,
    pub kind: Option<String>,
    pub trusted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
pub struct PhoneState {
    pub booted: bool,
    pub rotation: u8,
    pub release: String,
    pub sdk: u32,
    pub proxy: ProxyState,
}

/// A message from the phone to the browser.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PhoneMessage {
    State(PhoneState),
    Clipboard { text: String },
    ApkProgress { received: u64, size: u64 },
    ApkResult { ok: bool, message: String },
}

impl PhoneMessage {
    pub fn encode(&self) -> anyhow::Result<Vec<u8>> {
        encode(self, &[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_messages_round_trip() {
        let cases = [
            (
                ClientMessage::Key {
                    name: KeyName::VolumeUp,
                    action: KeyAction::Down,
                },
                Vec::new(),
            ),
            (ClientMessage::Rotate { rotation: 3 }, Vec::new()),
            (
                ClientMessage::ClipboardSet {
                    text: Some("caf\u{e9} \u{20ac}".to_owned()),
                    bytes: None,
                },
                Vec::new(),
            ),
            (
                ClientMessage::Text {
                    text: Some("hello".to_owned()),
                    bytes: None,
                },
                Vec::new(),
            ),
            (
                ClientMessage::ApkBegin {
                    name: "app.apk".to_owned(),
                    size: 3,
                    sha256: "00".repeat(32),
                },
                Vec::new(),
            ),
            (ClientMessage::ApkChunk, vec![0, 1, 2, 255]),
            (ClientMessage::ApkEnd, Vec::new()),
            (ClientMessage::ProxyCheck, Vec::new()),
        ];
        for (message, body) in cases {
            let bytes = message.encode(&body).unwrap();
            let (back, back_body) = ClientMessage::parse(&bytes).unwrap();
            assert_eq!(back, message);
            assert_eq!(back_body, body.as_slice());
        }
    }

    #[test]
    fn phone_messages_round_trip() {
        let state = PhoneMessage::State(PhoneState {
            booted: true,
            rotation: 1,
            release: "13".to_owned(),
            sdk: 33,
            proxy: ProxyState {
                mode: "auto".to_owned(),
                linked: true,
                kind: Some("burp".to_owned()),
                trusted: true,
            },
        });
        for message in [
            state,
            PhoneMessage::Clipboard { text: "x".to_owned() },
            PhoneMessage::ApkProgress { received: 5, size: 9 },
            PhoneMessage::ApkResult {
                ok: false,
                message: "nope".to_owned(),
            },
        ] {
            let bytes = message.encode().unwrap();
            let (header, body) = decode(&bytes).unwrap();
            assert!(body.is_empty());
            let back: PhoneMessage = serde_json::from_value(header).unwrap();
            assert_eq!(back, message);
        }
    }

    #[test]
    fn wire_layout_matches_the_browser() {
        let bytes = ClientMessage::ApkChunk.encode(b"AB").unwrap();
        let header = br#"{"type":"apk_chunk"}"#;
        assert_eq!(&bytes[..4], &u32::try_from(header.len()).unwrap().to_le_bytes());
        assert_eq!(&bytes[4..4 + header.len()], header);
        assert_eq!(&bytes[4 + header.len()..], b"AB");

        let raw = br#"{"type":"key","name":"home"}"#;
        let mut message = u32::try_from(raw.len()).unwrap().to_le_bytes().to_vec();
        message.extend_from_slice(raw);
        assert_eq!(
            ClientMessage::parse(&message).unwrap().0,
            ClientMessage::Key {
                name: KeyName::Home,
                action: KeyAction::Press
            }
        );
    }

    #[test]
    fn text_comes_from_the_body_as_the_browser_sends_it() {
        let with_header = |raw: &[u8], body: &[u8]| {
            let mut m = u32::try_from(raw.len()).unwrap().to_le_bytes().to_vec();
            m.extend_from_slice(raw);
            m.extend_from_slice(body);
            m
        };
        let text = "caf\u{e9} \u{20ac} \u{1f600}";
        let clip = with_header(
            format!(r#"{{"type":"clipboard_set","bytes":{}}}"#, text.len()).as_bytes(),
            text.as_bytes(),
        );
        let (message, _) = ClientMessage::parse(&clip).unwrap();
        assert_eq!(
            message,
            ClientMessage::ClipboardSet {
                text: Some(text.to_owned()),
                bytes: None
            }
        );
        let typed = with_header(br#"{"type":"text"}"#, b"hello");
        assert_eq!(ClientMessage::parse(&typed).unwrap().0.text(), Some("hello"));
        let header_wins = with_header(br#"{"type":"text","text":"hi","bytes":3}"#, b"abc");
        assert_eq!(ClientMessage::parse(&header_wins).unwrap().0.text(), Some("hi"));
        let short = with_header(br#"{"type":"text","bytes":9}"#, b"abc");
        assert!(ClientMessage::parse(&short).is_err());
        let bad = with_header(br#"{"type":"clipboard_set","bytes":2}"#, &[0xc3, 0x28]);
        assert!(ClientMessage::parse(&bad).is_err());
        let empty = with_header(br#"{"type":"clipboard_set","bytes":0}"#, b"");
        assert_eq!(ClientMessage::parse(&empty).unwrap().0.text(), Some(""));
    }

    #[test]
    fn malformed_messages_are_refused() {
        let with_len = |len: u32, rest: &[u8]| {
            let mut m = len.to_le_bytes().to_vec();
            m.extend_from_slice(rest);
            m
        };
        assert!(decode(&[1, 0]).is_err());
        assert!(decode(&with_len(1, b"{")).is_err());
        assert!(decode(&with_len(65537, b"{}")).is_err());
        assert!(decode(&with_len(10, b"{}")).is_err());
        assert!(decode(&with_len(2, b"{}")).is_err());
        assert!(decode(&with_len(12, b"{\"type\":3}  ")).is_err());
        assert!(ClientMessage::parse(&with_len(16, b"{\"type\":\"power\"}")).is_err());
        assert!(ClientMessage::parse(&ClientMessage::Rotate { rotation: 4 }.encode(&[]).unwrap()).is_err());
        let power = br#"{"type":"key","name":"power"}"#;
        assert!(ClientMessage::parse(&with_len(u32::try_from(power.len()).unwrap(), power)).is_err());
    }
}
