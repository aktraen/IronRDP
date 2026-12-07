//! RDP (set 1) scancodes and the `AKTPHONE` key names as Linux key codes; Android's `Generic.kl` maps the rest.

use crate::channel::KeyName;

pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
pub const KEY_BACK: u16 = 158;
pub const KEY_HOMEPAGE: u16 = 172;
pub const KEY_APPSELECT: u16 = 580;

/// Every key the virtual keyboard declares.
pub fn keyboard_keys() -> impl Iterator<Item = u16> {
    (1..=255u16).chain(core::iter::once(KEY_APPSELECT))
}

pub fn named_key(name: KeyName) -> u16 {
    match name {
        KeyName::Back => KEY_BACK,
        KeyName::Home => KEY_HOMEPAGE,
        KeyName::Recents => KEY_APPSELECT,
        KeyName::VolumeUp => KEY_VOLUMEUP,
        KeyName::VolumeDown => KEY_VOLUMEDOWN,
    }
}

/// Linux key code of a set 1 scancode, `None` for keys the phone has no use for (power included).
pub fn scancode_to_key(code: u8, extended: bool) -> Option<u16> {
    let key = if extended {
        match code {
            0x1c => 96,
            0x1d => 97,
            0x20 => 113,
            0x2e => KEY_VOLUMEDOWN,
            0x30 => KEY_VOLUMEUP,
            0x32 => KEY_HOMEPAGE,
            0x35 => 98,
            0x37 => 99,
            0x38 => 100,
            0x47 => 102,
            0x48 => 103,
            0x49 => 104,
            0x4b => 105,
            0x4d => 106,
            0x4f => 107,
            0x50 => 108,
            0x51 => 109,
            0x52 => 110,
            0x53 => 111,
            0x5b => 125,
            0x5c => 126,
            0x5d => 127,
            0x6a => KEY_BACK,
            _ => return None,
        }
    } else {
        match code {
            0x01..=0x53 | 0x56..=0x58 => u16::from(code),
            _ => return None,
        }
    };
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scancodes_map_to_linux_keys() {
        assert_eq!(scancode_to_key(0x1e, false), Some(30));
        assert_eq!(scancode_to_key(0x1c, false), Some(28));
        assert_eq!(scancode_to_key(0x1c, true), Some(96));
        assert_eq!(scancode_to_key(0x48, true), Some(103));
        assert_eq!(scancode_to_key(0x0e, false), Some(14));
        assert_eq!(scancode_to_key(0x5e, true), None);
        assert_eq!(scancode_to_key(0x60, false), None);
        assert!(keyboard_keys().any(|k| k == KEY_APPSELECT));
        assert_eq!(named_key(KeyName::Recents), KEY_APPSELECT);
    }
}
