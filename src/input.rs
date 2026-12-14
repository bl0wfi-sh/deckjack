//! Reading the Deck's controls from evdev and turning them into a GamepadState.
//!
//! When deckjack is launched from Steam (Game Mode), Steam Input hands the
//! running "game" a virtual Xbox-360-style pad (28de:11ff) with the user's
//! Steam Input layout already applied. That is the preferred source. Outside
//! Steam, the kernel's hid-steam driver exposes the Deck controller itself
//! (28de:1205); any other gamepad works as a last resort.

use std::fs;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};

use evdev::raw_stream::RawDevice;
use evdev::{AbsoluteAxisType, InputEventKind, Key};

use crate::report::{GamepadState, btn};

const VALVE: u16 = 0x28de;
const STEAM_VIRTUAL_PAD: u16 = 0x11ff;
const STEAM_DECK: u16 = 0x1205;

const BTN_GAMEPAD: u16 = 0x130;
const BTN_THUMBR: u16 = 0x13e;
const BTN_DPAD_UP: u16 = 0x220;
const BTN_DPAD_DOWN: u16 = 0x221;
const BTN_DPAD_LEFT: u16 = 0x222;
const BTN_DPAD_RIGHT: u16 = 0x223;
const BTN_TRIGGER_HAPPY1: u16 = 0x2c0;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;

#[derive(Clone, Debug)]
pub struct Candidate {
    pub path: PathBuf,
    pub name: String,
    pub vendor: u16,
    pub product: u16,
    pub score: u32,
}

impl Candidate {
    pub fn kind(&self) -> &'static str {
        match (self.vendor, self.product) {
            (VALVE, STEAM_VIRTUAL_PAD) => "Steam Input virtual pad",
            (VALVE, STEAM_DECK) => "Steam Deck controller (hid-steam)",
            _ => "generic gamepad",
        }
    }
}

fn event_index(path: &Path) -> u32 {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("event"))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

fn is_gamepad(dev: &RawDevice) -> bool {
    let has_south = dev
        .supported_keys()
        .is_some_and(|k| k.contains(Key::BTN_SOUTH));
    let has_x = dev
        .supported_absolute_axes()
        .is_some_and(|a| a.contains(AbsoluteAxisType::ABS_X));
    has_south && has_x
}

/// List every readable gamepad, best first.
pub fn candidates() -> (Vec<Candidate>, Vec<(PathBuf, io::Error)>) {
    let mut found = Vec::new();
    let mut errors = Vec::new();
    let Ok(dir) = fs::read_dir("/dev/input") else {
        return (found, errors);
    };
    for entry in dir.flatten() {
        let path = entry.path();
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("event"))
        {
            continue;
        }
        let dev = match RawDevice::open(&path) {
            Ok(d) => d,
            Err(e) => {
                errors.push((path, e));
                continue;
            }
        };
        if !is_gamepad(&dev) {
            continue;
        }
        let id = dev.input_id();
        let score = match (id.vendor(), id.product()) {
            (VALVE, STEAM_VIRTUAL_PAD) => 300,
            (VALVE, STEAM_DECK) => 200,
            _ => 100,
        };
        found.push(Candidate {
            name: dev.name().unwrap_or("?").to_string(),
            vendor: id.vendor(),
            product: id.product(),
            score,
            path,
        });
    }
    // Highest score first; among equals prefer the newest node, which is the
    // virtual pad Steam made for *this* launch.
    found.sort_by_key(|c| std::cmp::Reverse((c.score, event_index(&c.path))));
    (found, errors)
}

#[derive(Clone, Copy)]
enum AxisTarget {
    Stick(usize),
    Trigger(usize),
    HatX,
    HatY,
}

#[derive(Clone, Copy)]
struct AxisMap {
    target: AxisTarget,
    min: i32,
    max: i32,
}

pub struct Source {
    dev: RawDevice,
    pub info: Candidate,
    axes: Vec<Option<AxisMap>>,
    /// Working state, published on SYN_REPORT.
    pending: GamepadState,
    dpad_buttons: u8,
}

fn key_to_bit(code: u16) -> Option<u32> {
    match code {
        BTN_GAMEPAD..=BTN_THUMBR => Some((code - BTN_GAMEPAD) as u32),
        c if (BTN_TRIGGER_HAPPY1..BTN_TRIGGER_HAPPY1 + 16).contains(&c) => {
            Some(btn::EXTRA0 + (c - BTN_TRIGGER_HAPPY1) as u32)
        }
        _ => None,
    }
}

fn scale_stick(v: i32, min: i32, max: i32) -> i16 {
    if max <= min {
        return 0;
    }
    let (v, min, max) = (v as i64, min as i64, max as i64);
    let centre2 = min + max; // 2 * centre, avoids rounding the centre
    let half2 = max - min;
    let out = ((2 * v - centre2) * 32767) / half2;
    out.clamp(-32767, 32767) as i16
}

fn scale_trigger(v: i32, min: i32, max: i32) -> u16 {
    if max <= min {
        return 0;
    }
    let out = ((v as i64 - min as i64) * 32767) / (max as i64 - min as i64);
    out.clamp(0, 32767) as u16
}

impl Source {
    pub fn open(c: Candidate) -> io::Result<Source> {
        let dev = RawDevice::open(&c.path)?;
        set_nonblocking(dev.as_raw_fd())?;
        let abs = dev.get_abs_state()?;
        let mut axes = vec![None; abs.len()];
        let is_x360ish = !(c.vendor == VALVE && c.product == STEAM_DECK);
        if let Some(supported) = dev.supported_absolute_axes() {
            for a in supported.iter() {
                let target = match a {
                    AbsoluteAxisType::ABS_X => AxisTarget::Stick(0),
                    AbsoluteAxisType::ABS_Y => AxisTarget::Stick(1),
                    AbsoluteAxisType::ABS_RX => AxisTarget::Stick(2),
                    AbsoluteAxisType::ABS_RY => AxisTarget::Stick(3),
                    AbsoluteAxisType::ABS_Z if is_x360ish => AxisTarget::Trigger(0),
                    AbsoluteAxisType::ABS_RZ if is_x360ish => AxisTarget::Trigger(1),
                    // hid-steam reports triggers on HAT2Y (left) / HAT2X (right)
                    AbsoluteAxisType::ABS_HAT2Y => AxisTarget::Trigger(0),
                    AbsoluteAxisType::ABS_HAT2X => AxisTarget::Trigger(1),
                    AbsoluteAxisType::ABS_HAT0X => AxisTarget::HatX,
                    AbsoluteAxisType::ABS_HAT0Y => AxisTarget::HatY,
                    _ => continue,
                };
                let info = &abs[a.0 as usize];
                axes[a.0 as usize] = Some(AxisMap {
                    target,
                    min: info.minimum,
                    max: info.maximum,
                });
            }
        }
        let mut s = Source {
            dev,
            info: c,
            axes,
            pending: GamepadState::default(),
            dpad_buttons: 0,
        };
        s.resync()?;
        Ok(s)
    }

    pub fn fd(&self) -> RawFd {
        self.dev.as_raw_fd()
    }

    pub fn state(&self) -> GamepadState {
        self.pending
    }

    /// Rebuild the whole state from the kernel (start-up and SYN_DROPPED).
    fn resync(&mut self) -> io::Result<()> {
        let mut st = GamepadState::default();
        self.dpad_buttons = 0;
        for key in self.dev.get_key_state()?.iter() {
            self.apply_key(&mut st, key.0, 1);
        }
        let abs = self.dev.get_abs_state()?;
        for (code, map) in self.axes.clone().iter().enumerate() {
            if map.is_some() {
                self.apply_abs(&mut st, code as u16, abs[code].value);
            }
        }
        self.pending = st;
        Ok(())
    }

    fn apply_key(&mut self, st: &mut GamepadState, code: u16, value: i32) {
        let down = value != 0;
        if let Some(bit) = key_to_bit(code) {
            st.set_button(bit, down);
            return;
        }
        let mask = match code {
            BTN_DPAD_UP => 1,
            BTN_DPAD_DOWN => 2,
            BTN_DPAD_LEFT => 4,
            BTN_DPAD_RIGHT => 8,
            _ => return,
        };
        if down {
            self.dpad_buttons |= mask;
        } else {
            self.dpad_buttons &= !mask;
        }
        let d = self.dpad_buttons;
        st.hat_x = (d >> 3 & 1) as i8 - (d >> 2 & 1) as i8;
        st.hat_y = (d >> 1 & 1) as i8 - (d & 1) as i8;
    }

    fn apply_abs(&mut self, st: &mut GamepadState, code: u16, value: i32) {
        let Some(Some(m)) = self.axes.get(code as usize).copied() else {
            return;
        };
        match m.target {
            AxisTarget::Stick(i) => st.sticks[i] = scale_stick(value, m.min, m.max),
            AxisTarget::Trigger(i) => st.triggers[i] = scale_trigger(value, m.min, m.max),
            AxisTarget::HatX => st.hat_x = value.signum() as i8,
            AxisTarget::HatY => st.hat_y = value.signum() as i8,
        }
    }

    /// Drain pending events. Returns Ok(true) if a complete frame (SYN_REPORT)
    /// arrived, i.e. `state()` may have changed. An Err means the device is
    /// gone or broken and should be reopened.
    pub fn pump(&mut self) -> io::Result<bool> {
        let mut st = self.pending;
        let mut frame = false;
        let mut dropped = false;
        let events: Vec<_> = match self.dev.fetch_events() {
            Ok(it) => it.collect(),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) => return Err(e),
        };
        for ev in events {
            match ev.kind() {
                InputEventKind::Key(k) => self.apply_key(&mut st, k.0, ev.value()),
                InputEventKind::AbsAxis(a) => self.apply_abs(&mut st, a.0, ev.value()),
                InputEventKind::Synchronization(s) if s.0 == SYN_REPORT => {
                    self.pending = st;
                    frame = true;
                }
                InputEventKind::Synchronization(s) if s.0 == SYN_DROPPED => dropped = true,
                _ => {}
            }
        }
        if dropped {
            self.resync()?;
            frame = true;
        }
        Ok(frame)
    }
}

pub fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: plain fcntl on a valid descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stick_scaling() {
        assert_eq!(scale_stick(-32768, -32768, 32767), -32767);
        assert_eq!(scale_stick(32767, -32768, 32767), 32767);
        assert_eq!(scale_stick(0, -32768, 32767), 0);
        assert_eq!(scale_stick(128, 0, 255), 128);
        assert_eq!(scale_stick(0, 0, 255), -32767);
    }

    #[test]
    fn trigger_scaling() {
        assert_eq!(scale_trigger(0, 0, 255), 0);
        assert_eq!(scale_trigger(255, 0, 255), 32767);
        assert_eq!(scale_trigger(32767, 0, 32767), 32767);
    }

    #[test]
    fn key_bits() {
        assert_eq!(key_to_bit(0x130), Some(btn::SOUTH));
        assert_eq!(key_to_bit(0x13b), Some(btn::START));
        assert_eq!(key_to_bit(0x2c0), Some(16));
        assert_eq!(key_to_bit(0x2cf), Some(31));
        assert_eq!(key_to_bit(0x2d0), None);
    }
}
