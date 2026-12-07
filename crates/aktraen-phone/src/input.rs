//! The input thread: owns the uinput devices and turns RDP input into touch and key events.

use core::time::Duration;
use std::sync::mpsc;

use ironrdp_server::{
    KeyboardEvent, MouseButton, MouseEvent, RdpServerInputHandler, RdpeiHandler, RdpeiServer, RdpeiServerFactory,
    ServerEvent, ServerEventSender, TouchContactFlags, TouchEventPdu,
};
use tracing::{debug, warn};

use crate::channel::KeyAction;
use crate::helper::{HelperLink, ToHelper};
use crate::touch::{Contact, MouseAction, MouseFinger, MouseInput, Phase, TouchState};
use crate::uinput::Device;

const GESTURE_STEP: Duration = Duration::from_millis(12);

#[derive(Debug)]
pub enum InputCommand {
    Touch(Vec<Contact>),
    Mouse(MouseInput),
    Scancode { code: u8, extended: bool, down: bool },
    Key { key: u16, action: KeyAction },
    ReleaseAll,
}

pub struct InputDevices {
    pub touch: Device,
    pub keys: Device,
}

/// Runs the input thread; it ends when every sender is gone.
pub fn spawn(devices: InputDevices, width: u16, height: u16) -> anyhow::Result<mpsc::Sender<InputCommand>> {
    let (tx, rx) = mpsc::channel::<InputCommand>();
    std::thread::Builder::new()
        .name("input".to_owned())
        .spawn(move || run(devices, width, height, &rx))?;
    Ok(tx)
}

fn run(mut devices: InputDevices, width: u16, height: u16, rx: &mpsc::Receiver<InputCommand>) {
    let mut touch = TouchState::new(width, height);
    let mut mouse = MouseFinger::new(width, height);
    while let Ok(command) = rx.recv() {
        let result = match command {
            InputCommand::Touch(contacts) => devices.touch.write(&touch.apply(&contacts)),
            InputCommand::ReleaseAll => {
                mouse = MouseFinger::new(width, height);
                devices.touch.write(&touch.release_all())
            }
            InputCommand::Mouse(input) => match mouse.map(input) {
                MouseAction::Frames(frames) => {
                    let gesture = frames.len() > 1;
                    frames.iter().try_for_each(|frame| {
                        devices.touch.write(&touch.apply(frame))?;
                        if gesture {
                            std::thread::sleep(GESTURE_STEP);
                        }
                        anyhow::Ok(())
                    })
                }
                MouseAction::Key(key) => press(&mut devices.keys, key, KeyAction::Press),
                MouseAction::None => Ok(()),
            },
            InputCommand::Scancode { code, extended, down } => match crate::keymap::scancode_to_key(code, extended) {
                Some(key) => devices.keys.key(key, down),
                None => {
                    debug!(code, extended, "unmapped scancode");
                    Ok(())
                }
            },
            InputCommand::Key { key, action } => press(&mut devices.keys, key, action),
        };
        if let Err(error) = result {
            warn!(%error, "input");
        }
    }
}

fn press(keys: &mut Device, key: u16, action: KeyAction) -> anyhow::Result<()> {
    match action {
        KeyAction::Down => keys.key(key, true),
        KeyAction::Up => keys.key(key, false),
        KeyAction::Press => {
            keys.key(key, true)?;
            std::thread::sleep(Duration::from_millis(40));
            keys.key(key, false)
        }
    }
}

/// RDP keyboard and mouse: scancodes to the keyboard, mouse to one finger, unicode to the helper as text.
pub struct InputHandler {
    pub input: mpsc::Sender<InputCommand>,
    pub helper: HelperLink,
    pub high_surrogate: Option<u16>,
}

impl InputHandler {
    fn send(&self, command: InputCommand) {
        if self.input.send(command).is_err() {
            warn!("input thread gone");
        }
    }
}

impl RdpServerInputHandler for InputHandler {
    fn keyboard(&mut self, event: KeyboardEvent) {
        match event {
            KeyboardEvent::Pressed { code, extended } => self.send(InputCommand::Scancode {
                code,
                extended,
                down: true,
            }),
            KeyboardEvent::Released { code, extended } => self.send(InputCommand::Scancode {
                code,
                extended,
                down: false,
            }),
            KeyboardEvent::UnicodePressed(unit) => {
                let text = match (self.high_surrogate.take(), unit) {
                    (_, 0xd800..=0xdbff) => {
                        self.high_surrogate = Some(unit);
                        None
                    }
                    (Some(high), 0xdc00..=0xdfff) => String::from_utf16(&[high, unit]).ok(),
                    (_, unit) => String::from_utf16(&[unit]).ok(),
                };
                if let Some(text) = text {
                    self.helper.send(&ToHelper::Text { text });
                }
            }
            KeyboardEvent::UnicodeReleased(_) | KeyboardEvent::Synchronize(_) => {}
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        let input = match event {
            MouseEvent::Move { x, y } => MouseInput::Move {
                x: i32::from(x),
                y: i32::from(y),
            },
            MouseEvent::Button {
                x,
                y,
                button: MouseButton::Left,
                pressed,
            } => MouseInput::Left {
                x: i32::from(x),
                y: i32::from(y),
                pressed,
            },
            MouseEvent::Button {
                button: MouseButton::Right,
                pressed,
                ..
            } => MouseInput::Right { pressed },
            MouseEvent::Button {
                button: MouseButton::Middle,
                pressed,
                ..
            } => MouseInput::Middle { pressed },
            MouseEvent::VerticalScroll { value } => MouseInput::Wheel {
                vertical: true,
                value: i32::from(value),
            },
            MouseEvent::HorizontalScroll { value } => MouseInput::Wheel {
                vertical: false,
                value: i32::from(value),
            },
            _ => return,
        };
        self.send(InputCommand::Mouse(input));
    }
}

/// RDPEI touch frames, in desktop pixels (= panel pixels).
struct TouchHandler {
    input: mpsc::Sender<InputCommand>,
}

impl RdpeiHandler for TouchHandler {
    fn touch(&mut self, pdu: TouchEventPdu) {
        for frame in pdu.frames {
            let contacts: Vec<Contact> = frame
                .contacts
                .iter()
                .filter_map(|c| {
                    let flags = c.contact_flags;
                    let phase = if flags.contains(TouchContactFlags::CANCELED) {
                        Phase::Cancel
                    } else if flags.contains(TouchContactFlags::UP) {
                        Phase::Up
                    } else if flags.contains(TouchContactFlags::DOWN) {
                        Phase::Down
                    } else if flags.contains(TouchContactFlags::UPDATE) && flags.contains(TouchContactFlags::INCONTACT)
                    {
                        Phase::Move
                    } else {
                        return None;
                    };
                    Some(Contact {
                        id: u32::from(c.contact_id),
                        phase,
                        x: c.x,
                        y: c.y,
                    })
                })
                .collect();
            if !contacts.is_empty() && self.input.send(InputCommand::Touch(contacts)).is_err() {
                warn!("input thread gone");
            }
        }
    }
}

impl Drop for TouchHandler {
    fn drop(&mut self) {
        let _ = self.input.send(InputCommand::ReleaseAll);
    }
}

pub struct TouchFactory {
    pub input: mpsc::Sender<InputCommand>,
}

impl ServerEventSender for TouchFactory {
    fn set_sender(&mut self, _sender: tokio::sync::mpsc::UnboundedSender<ServerEvent>) {}
}

impl RdpeiServerFactory for TouchFactory {
    fn build_server(&self) -> RdpeiServer {
        RdpeiServer::new(Box::new(TouchHandler {
            input: self.input.clone(),
        }))
    }
}
