//! The two virtual input devices: a direct multi-touch screen and a keyboard.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;

use anyhow::Context as _;

use crate::touch::{
    ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, BTN_TOUCH, EV_ABS, EV_KEY, EV_SYN, Event,
    SLOTS, SYN_REPORT,
};

pub const TOUCH_NAME: &str = "aktraen-touch";
pub const KEYS_NAME: &str = "aktraen-keys";

const fn iow(nr: libc::Ioctl, size: libc::Ioctl) -> libc::Ioctl {
    (1 << 30) | (size << 16) | (0x55 << 8) | nr
}

const UI_DEV_CREATE: libc::Ioctl = (0x55 << 8) | 1;
const UI_DEV_DESTROY: libc::Ioctl = (0x55 << 8) | 2;
const UI_DEV_SETUP: libc::Ioctl = iow(3, 92);
const UI_ABS_SETUP: libc::Ioctl = iow(4, 28);
const UI_SET_EVBIT: libc::Ioctl = iow(100, 4);
const UI_SET_KEYBIT: libc::Ioctl = iow(101, 4);
const UI_SET_ABSBIT: libc::Ioctl = iow(103, 4);
const UI_SET_PROPBIT: libc::Ioctl = iow(110, 4);
const INPUT_PROP_DIRECT: i32 = 1;
const BUS_VIRTUAL: u16 = 6;
const VENDOR: u16 = 0x4b54;

#[repr(C)]
struct UinputSetup {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct UinputAbsSetup {
    code: u16,
    _pad: u16,
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

const _: () = assert!(size_of::<UinputSetup>() == 92);
const _: () = assert!(size_of::<UinputAbsSetup>() == 28);

pub struct Device {
    file: File,
}

fn ioctl_int(file: &File, request: libc::Ioctl, value: i32) -> io::Result<()> {
    // SAFETY: the uinput "set bit" requests take an int argument by value.
    let ret = unsafe { libc::ioctl(file.as_raw_fd(), request, value) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn ioctl_ptr<T>(file: &File, request: libc::Ioctl, arg: &T) -> io::Result<()> {
    // SAFETY: `arg` is a live, properly sized `#[repr(C)]` struct matching the request's argument.
    let ret = unsafe { libc::ioctl(file.as_raw_fd(), request, core::ptr::from_ref(arg)) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn ioctl_none(file: &File, request: libc::Ioctl) -> io::Result<()> {
    // SAFETY: UI_DEV_CREATE and UI_DEV_DESTROY take no argument.
    let ret = unsafe { libc::ioctl(file.as_raw_fd(), request) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn code(value: u16) -> i32 {
    i32::from(value)
}

impl Device {
    fn open() -> anyhow::Result<File> {
        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")
            .context("open /dev/uinput")
    }

    fn create(file: File, name: &str, product: u16) -> anyhow::Result<Self> {
        let mut setup = UinputSetup {
            bustype: BUS_VIRTUAL,
            vendor: VENDOR,
            product,
            version: 1,
            name: [0; 80],
            ff_effects_max: 0,
        };
        let bytes = name.as_bytes();
        let len = bytes.len().min(79);
        setup.name[..len].copy_from_slice(&bytes[..len]);
        ioctl_ptr(&file, UI_DEV_SETUP, &setup).context("UI_DEV_SETUP")?;
        ioctl_none(&file, UI_DEV_CREATE).context("UI_DEV_CREATE")?;
        Ok(Self { file })
    }

    /// The touchscreen: protocol B, `SLOTS` slots, direct, axes = the panel.
    pub fn touchscreen(width: u16, height: u16) -> anyhow::Result<Self> {
        let file = Self::open()?;
        for ev in [EV_SYN, EV_KEY, EV_ABS] {
            ioctl_int(&file, UI_SET_EVBIT, code(ev)).context("UI_SET_EVBIT")?;
        }
        ioctl_int(&file, UI_SET_KEYBIT, code(BTN_TOUCH)).context("UI_SET_KEYBIT")?;
        ioctl_int(&file, UI_SET_PROPBIT, INPUT_PROP_DIRECT).context("UI_SET_PROPBIT")?;
        let slots = i32::try_from(SLOTS).context("slots")? - 1;
        for (axis, maximum) in [
            (ABS_MT_SLOT, slots),
            (ABS_MT_TRACKING_ID, 65535),
            (ABS_MT_POSITION_X, i32::from(width) - 1),
            (ABS_MT_POSITION_Y, i32::from(height) - 1),
        ] {
            ioctl_int(&file, UI_SET_ABSBIT, code(axis)).context("UI_SET_ABSBIT")?;
            let abs = UinputAbsSetup {
                code: axis,
                _pad: 0,
                value: 0,
                minimum: 0,
                maximum,
                fuzz: 0,
                flat: 0,
                resolution: 0,
            };
            ioctl_ptr(&file, UI_ABS_SETUP, &abs).context("UI_ABS_SETUP")?;
        }
        Self::create(file, TOUCH_NAME, 1)
    }

    /// The keyboard: every key code `1..=255` plus `KEY_APPSELECT`.
    pub fn keyboard() -> anyhow::Result<Self> {
        let file = Self::open()?;
        for ev in [EV_SYN, EV_KEY] {
            ioctl_int(&file, UI_SET_EVBIT, code(ev)).context("UI_SET_EVBIT")?;
        }
        for key in crate::keymap::keyboard_keys() {
            ioctl_int(&file, UI_SET_KEYBIT, code(key)).context("UI_SET_KEYBIT")?;
        }
        Self::create(file, KEYS_NAME, 2)
    }

    /// Writes events in one `write` (the kernel stamps the time).
    pub fn write(&mut self, events: &[Event]) -> anyhow::Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::with_capacity(events.len() * 24);
        for (kind, code, value) in events {
            buf.extend_from_slice(&[0u8; 16]);
            buf.extend_from_slice(&kind.to_ne_bytes());
            buf.extend_from_slice(&code.to_ne_bytes());
            buf.extend_from_slice(&value.to_ne_bytes());
        }
        self.file.write_all(&buf).context("write input events")
    }

    pub fn key(&mut self, key: u16, down: bool) -> anyhow::Result<()> {
        self.write(&[(EV_KEY, key, i32::from(down)), (EV_SYN, SYN_REPORT, 0)])
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = ioctl_none(&self.file, UI_DEV_DESTROY);
    }
}
