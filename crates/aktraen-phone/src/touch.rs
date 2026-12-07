//! Touch and mouse input as Linux multi-touch protocol B events, in panel coordinates.
//!
//! Android rotates direct touch itself, so contacts always arrive and leave in panel pixels.

pub const SLOTS: usize = 10;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;
pub const SYN_REPORT: u16 = 0;
pub const BTN_TOUCH: u16 = 0x14a;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;

/// One input event: (type, code, value).
pub type Event = (u16, u16, i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Down,
    Move,
    Up,
    Cancel,
}

/// One finger in one frame. `id` is the client's contact id; the mouse finger uses [`MOUSE_CONTACT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contact {
    pub id: u32,
    pub phase: Phase,
    pub x: i32,
    pub y: i32,
}

pub const MOUSE_CONTACT: u32 = 0x1_0000;

#[derive(Debug, Clone, Copy)]
struct Slot {
    contact: u32,
    x: i32,
    y: i32,
}

/// Maps client contacts to protocol B slots and tracking ids.
#[derive(Debug)]
pub struct TouchState {
    width: i32,
    height: i32,
    slots: [Option<Slot>; SLOTS],
    next_tracking_id: i32,
    touching: bool,
}

impl TouchState {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            width: i32::from(width),
            height: i32::from(height),
            slots: [None; SLOTS],
            next_tracking_id: 0,
            touching: false,
        }
    }

    fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        (x.clamp(0, self.width - 1), y.clamp(0, self.height - 1))
    }

    fn slot_of(&self, contact: u32) -> Option<usize> {
        self.slots.iter().position(|s| s.is_some_and(|s| s.contact == contact))
    }

    pub fn active(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    fn slot_index(slot: usize) -> i32 {
        i32::try_from(slot).unwrap_or_default()
    }

    /// Applies one frame and returns the events to write, ending with `SYN_REPORT` (empty if nothing changed).
    pub fn apply(&mut self, contacts: &[Contact]) -> Vec<Event> {
        let mut events = Vec::new();
        for contact in contacts {
            let (x, y) = self.clamp(contact.x, contact.y);
            match (contact.phase, self.slot_of(contact.id)) {
                (Phase::Down | Phase::Move, Some(slot)) => {
                    let Some(state) = self.slots.get_mut(slot).and_then(Option::as_mut) else {
                        continue;
                    };
                    if state.x == x && state.y == y {
                        continue;
                    }
                    events.push((EV_ABS, ABS_MT_SLOT, Self::slot_index(slot)));
                    if state.x != x {
                        events.push((EV_ABS, ABS_MT_POSITION_X, x));
                    }
                    if state.y != y {
                        events.push((EV_ABS, ABS_MT_POSITION_Y, y));
                    }
                    state.x = x;
                    state.y = y;
                }
                (Phase::Down | Phase::Move, None) => {
                    let Some(slot) = self.slots.iter().position(Option::is_none) else {
                        continue;
                    };
                    let tracking_id = self.next_tracking_id;
                    self.next_tracking_id = (self.next_tracking_id + 1) % 65536;
                    if let Some(entry) = self.slots.get_mut(slot) {
                        *entry = Some(Slot {
                            contact: contact.id,
                            x,
                            y,
                        });
                    }
                    events.extend([
                        (EV_ABS, ABS_MT_SLOT, Self::slot_index(slot)),
                        (EV_ABS, ABS_MT_TRACKING_ID, tracking_id),
                        (EV_ABS, ABS_MT_POSITION_X, x),
                        (EV_ABS, ABS_MT_POSITION_Y, y),
                    ]);
                }
                (Phase::Up | Phase::Cancel, Some(slot)) => {
                    if let Some(entry) = self.slots.get_mut(slot) {
                        *entry = None;
                    }
                    events.extend([
                        (EV_ABS, ABS_MT_SLOT, Self::slot_index(slot)),
                        (EV_ABS, ABS_MT_TRACKING_ID, -1),
                    ]);
                }
                (Phase::Up | Phase::Cancel, None) => {}
            }
        }
        self.finish(events)
    }

    /// Lifts every finger (client gone).
    pub fn release_all(&mut self) -> Vec<Event> {
        let contacts: Vec<Contact> = self
            .slots
            .iter()
            .flatten()
            .map(|s| Contact {
                id: s.contact,
                phase: Phase::Cancel,
                x: s.x,
                y: s.y,
            })
            .collect();
        self.apply(&contacts)
    }

    fn finish(&mut self, mut events: Vec<Event>) -> Vec<Event> {
        if events.is_empty() {
            return events;
        }
        let touching = self.active() > 0;
        if touching != self.touching {
            events.push((EV_KEY, BTN_TOUCH, i32::from(touching)));
            self.touching = touching;
        }
        events.push((EV_SYN, SYN_REPORT, 0));
        events
    }
}

/// What a mouse event becomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MouseAction {
    /// Touch frames to play in order, a few milliseconds apart.
    Frames(Vec<Vec<Contact>>),
    /// A named key press (right button = back, middle button = home).
    Key(u16),
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseInput {
    Move {
        x: i32,
        y: i32,
    },
    Left {
        x: i32,
        y: i32,
        pressed: bool,
    },
    Right {
        pressed: bool,
    },
    Middle {
        pressed: bool,
    },
    /// Positive = wheel away from the user (content scrolls up).
    Wheel {
        vertical: bool,
        value: i32,
    },
}

pub const SWIPE_DISTANCE: i32 = 240;
pub const SWIPE_STEPS: i32 = 8;

/// One finger driven by the RDP mouse: left button = touch, wheel = short swipe.
#[derive(Debug)]
pub struct MouseFinger {
    width: i32,
    height: i32,
    down: bool,
    x: i32,
    y: i32,
}

impl MouseFinger {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            width: i32::from(width),
            height: i32::from(height),
            down: false,
            x: i32::from(width) / 2,
            y: i32::from(height) / 2,
        }
    }

    fn contact(&self, phase: Phase) -> Contact {
        Contact {
            id: MOUSE_CONTACT,
            phase,
            x: self.x,
            y: self.y,
        }
    }

    pub fn map(&mut self, input: MouseInput) -> MouseAction {
        match input {
            MouseInput::Move { x, y } => {
                self.x = x.clamp(0, self.width - 1);
                self.y = y.clamp(0, self.height - 1);
                if self.down {
                    MouseAction::Frames(vec![vec![self.contact(Phase::Move)]])
                } else {
                    MouseAction::None
                }
            }
            MouseInput::Left { x, y, pressed } => {
                self.x = x.clamp(0, self.width - 1);
                self.y = y.clamp(0, self.height - 1);
                match (pressed, self.down) {
                    (true, false) => {
                        self.down = true;
                        MouseAction::Frames(vec![vec![self.contact(Phase::Down)]])
                    }
                    (true, true) => MouseAction::Frames(vec![vec![self.contact(Phase::Move)]]),
                    (false, true) => {
                        self.down = false;
                        MouseAction::Frames(vec![vec![self.contact(Phase::Up)]])
                    }
                    (false, false) => MouseAction::None,
                }
            }
            MouseInput::Right { pressed: true } => MouseAction::Key(crate::keymap::KEY_BACK),
            MouseInput::Middle { pressed: true } => MouseAction::Key(crate::keymap::KEY_HOMEPAGE),
            MouseInput::Right { pressed: false } | MouseInput::Middle { pressed: false } => MouseAction::None,
            MouseInput::Wheel { vertical, value } => {
                if self.down || value == 0 {
                    return MouseAction::None;
                }
                self.swipe(vertical, value.signum())
            }
        }
    }

    /// Wheel up drags the finger down (content follows the finger), wheel right drags it left.
    fn swipe(&self, vertical: bool, direction: i32) -> MouseAction {
        let (len, pos) = if vertical {
            (self.height, self.y)
        } else {
            (self.width, self.x)
        };
        let margin = len / 10;
        let delta = if vertical { direction } else { -direction } * SWIPE_DISTANCE.min(len - 2 * margin - 1);
        let start = pos.clamp(
            margin.max(margin - delta),
            (len - 1 - margin).min(len - 1 - margin - delta),
        );
        let frames = (0..=SWIPE_STEPS)
            .map(|step| {
                let along = start + delta * step / SWIPE_STEPS;
                let (x, y) = if vertical { (self.x, along) } else { (along, self.y) };
                let phase = match step {
                    0 => Phase::Down,
                    _ => Phase::Move,
                };
                vec![Contact {
                    id: MOUSE_CONTACT,
                    phase,
                    x,
                    y,
                }]
            })
            .chain(core::iter::once({
                let end = start + delta;
                let (x, y) = if vertical { (self.x, end) } else { (end, self.y) };
                vec![Contact {
                    id: MOUSE_CONTACT,
                    phase: Phase::Up,
                    x,
                    y,
                }]
            }))
            .collect();
        MouseAction::Frames(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(id: u32, phase: Phase, x: i32, y: i32) -> Contact {
        Contact { id, phase, x, y }
    }

    #[test]
    fn one_finger_tap() {
        let mut t = TouchState::new(720, 1600);
        assert_eq!(
            t.apply(&[c(1, Phase::Down, 10, 20)]),
            vec![
                (EV_ABS, ABS_MT_SLOT, 0),
                (EV_ABS, ABS_MT_TRACKING_ID, 0),
                (EV_ABS, ABS_MT_POSITION_X, 10),
                (EV_ABS, ABS_MT_POSITION_Y, 20),
                (EV_KEY, BTN_TOUCH, 1),
                (EV_SYN, SYN_REPORT, 0),
            ]
        );
        assert_eq!(
            t.apply(&[c(1, Phase::Move, 10, 25)]),
            vec![
                (EV_ABS, ABS_MT_SLOT, 0),
                (EV_ABS, ABS_MT_POSITION_Y, 25),
                (EV_SYN, SYN_REPORT, 0)
            ]
        );
        assert!(t.apply(&[c(1, Phase::Move, 10, 25)]).is_empty());
        assert_eq!(
            t.apply(&[c(1, Phase::Up, 10, 25)]),
            vec![
                (EV_ABS, ABS_MT_SLOT, 0),
                (EV_ABS, ABS_MT_TRACKING_ID, -1),
                (EV_KEY, BTN_TOUCH, 0),
                (EV_SYN, SYN_REPORT, 0),
            ]
        );
        assert!(t.apply(&[c(1, Phase::Up, 10, 25)]).is_empty());
    }

    #[test]
    fn two_fingers_get_their_own_slots_and_fresh_tracking_ids() {
        let mut t = TouchState::new(720, 1600);
        t.apply(&[c(7, Phase::Down, 100, 100), c(3, Phase::Down, 200, 200)]);
        assert_eq!(t.active(), 2);
        let up = t.apply(&[c(7, Phase::Up, 100, 100)]);
        assert_eq!(
            up,
            vec![
                (EV_ABS, ABS_MT_SLOT, 0),
                (EV_ABS, ABS_MT_TRACKING_ID, -1),
                (EV_SYN, SYN_REPORT, 0)
            ]
        );
        let down = t.apply(&[c(9, Phase::Down, 5, 5)]);
        assert_eq!(&down[..2], &[(EV_ABS, ABS_MT_SLOT, 0), (EV_ABS, ABS_MT_TRACKING_ID, 2)]);
        assert_eq!(t.active(), 2);
    }

    #[test]
    fn clamps_to_the_panel_and_caps_slots() {
        let mut t = TouchState::new(720, 1600);
        let ev = t.apply(&[c(1, Phase::Down, -5, 5000)]);
        assert!(ev.contains(&(EV_ABS, ABS_MT_POSITION_X, 0)));
        assert!(ev.contains(&(EV_ABS, ABS_MT_POSITION_Y, 1599)));
        let many: Vec<Contact> = (10..30).map(|id| c(id, Phase::Down, 1, 1)).collect();
        t.apply(&many);
        assert_eq!(t.active(), SLOTS);
    }

    #[test]
    fn move_without_down_starts_a_contact_and_cancel_lifts() {
        let mut t = TouchState::new(720, 1600);
        let ev = t.apply(&[c(4, Phase::Move, 1, 2)]);
        assert!(ev.contains(&(EV_ABS, ABS_MT_TRACKING_ID, 0)));
        let ev = t.apply(&[c(4, Phase::Cancel, 1, 2)]);
        assert!(ev.contains(&(EV_ABS, ABS_MT_TRACKING_ID, -1)));
        assert_eq!(t.active(), 0);
    }

    #[test]
    fn release_all_lifts_everything() {
        let mut t = TouchState::new(720, 1600);
        t.apply(&[c(1, Phase::Down, 1, 1), c(2, Phase::Down, 2, 2)]);
        let ev = t.release_all();
        assert_eq!(ev.iter().filter(|e| **e == (EV_ABS, ABS_MT_TRACKING_ID, -1)).count(), 2);
        assert_eq!(ev.last(), Some(&(EV_SYN, SYN_REPORT, 0)));
        assert!(ev.contains(&(EV_KEY, BTN_TOUCH, 0)));
        assert!(t.release_all().is_empty());
    }

    #[test]
    fn mouse_left_button_is_one_finger() {
        let mut m = MouseFinger::new(720, 1600);
        assert_eq!(m.map(MouseInput::Move { x: 5, y: 6 }), MouseAction::None);
        assert_eq!(
            m.map(MouseInput::Left {
                x: 10,
                y: 20,
                pressed: true
            }),
            MouseAction::Frames(vec![vec![c(MOUSE_CONTACT, Phase::Down, 10, 20)]])
        );
        assert_eq!(
            m.map(MouseInput::Move { x: 12, y: 2000 }),
            MouseAction::Frames(vec![vec![c(MOUSE_CONTACT, Phase::Move, 12, 1599)]])
        );
        assert_eq!(
            m.map(MouseInput::Left {
                x: 13,
                y: 30,
                pressed: false
            }),
            MouseAction::Frames(vec![vec![c(MOUSE_CONTACT, Phase::Up, 13, 30)]])
        );
        assert_eq!(
            m.map(MouseInput::Left {
                x: 13,
                y: 30,
                pressed: false
            }),
            MouseAction::None
        );
        assert_eq!(
            m.map(MouseInput::Right { pressed: true }),
            MouseAction::Key(crate::keymap::KEY_BACK)
        );
    }

    #[test]
    fn wheel_is_a_short_swipe_inside_the_panel() {
        let mut m = MouseFinger::new(720, 1600);
        m.map(MouseInput::Move { x: 300, y: 1590 });
        let MouseAction::Frames(frames) = m.map(MouseInput::Wheel {
            vertical: true,
            value: 120,
        }) else {
            panic!("no swipe");
        };
        assert_eq!(frames.len(), usize::try_from(SWIPE_STEPS).unwrap() + 2);
        let first = frames.first().unwrap()[0];
        let last = frames.last().unwrap()[0];
        assert_eq!(first.phase, Phase::Down);
        assert_eq!(last.phase, Phase::Up);
        assert_eq!(last.y - first.y, SWIPE_DISTANCE);
        assert!(first.y >= 160 && last.y <= 1600 - 160);
        assert!(frames.iter().all(|f| f[0].x == 300));

        let MouseAction::Frames(frames) = m.map(MouseInput::Wheel {
            vertical: true,
            value: -120,
        }) else {
            panic!("no swipe");
        };
        assert_eq!(frames.last().unwrap()[0].y - frames[0][0].y, -SWIPE_DISTANCE);

        let MouseAction::Frames(frames) = m.map(MouseInput::Wheel {
            vertical: false,
            value: 120,
        }) else {
            panic!("no swipe");
        };
        assert_eq!(frames.last().unwrap()[0].x - frames[0][0].x, -SWIPE_DISTANCE);

        m.map(MouseInput::Left {
            x: 1,
            y: 1,
            pressed: true,
        });
        assert_eq!(
            m.map(MouseInput::Wheel {
                vertical: true,
                value: 120
            }),
            MouseAction::None
        );
    }

    #[test]
    fn mouse_and_touch_share_the_slots() {
        let mut t = TouchState::new(720, 1600);
        let mut m = MouseFinger::new(720, 1600);
        let MouseAction::Frames(frames) = m.map(MouseInput::Left {
            x: 50,
            y: 60,
            pressed: true,
        }) else {
            panic!("no frame");
        };
        t.apply(&frames[0]);
        t.apply(&[c(0, Phase::Down, 1, 1)]);
        assert_eq!(t.active(), 2);
    }
}
