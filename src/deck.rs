//! The Deck's built-in controller (USB 28de:1205): find it, read its USB
//! identity and HID descriptors from sysfs (so the clone is byte-for-byte the
//! real thing), and decode its state reports for the status screen.
//!
//! The controller exposes three HID interfaces with the same VID/PID:
//! 0 = mouse and 1 = keyboard ("lizard mode", silent once Steam takes over),
//! 2 = Valve's vendor interface carrying 64-byte state reports plus 64-byte
//! feature reports for commands (settings, haptics, serial, ...).

use std::fs;
use std::path::{Path, PathBuf};

use crate::report::{GamepadState, btn};

pub const VALVE: u16 = 0x28de;
pub const DECK_PID: u16 = 0x1205;
pub const CONTROLLER_INTERFACE: u8 = 2;
pub const REPORT_LEN: usize = 64;
pub const HID_CLASS: u8 = 3;

#[derive(Clone, Debug)]
pub struct Interface {
    pub number: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub report_desc: Vec<u8>,
    pub max_packet: u16,
    /// Full-speed interval in ms.
    pub interval_ms: u8,
    pub hidraw: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct DeckUsb {
    pub sysfs: PathBuf,
    pub bcd_device: u16,
    pub manufacturer: String,
    pub product: String,
    pub serial: String,
    /// HID interfaces only; these are what the clone reproduces.
    pub interfaces: Vec<Interface>,
    /// Non-HID interfaces left out of the clone: (number, class).
    pub skipped: Vec<(u8, u8)>,
}

fn read(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

fn read_hex(p: &Path) -> Option<u32> {
    u32::from_str_radix(&read(p)?, 16).ok()
}

/// Fallback descriptors, used only if sysfs can't provide the real ones.
pub mod fallback {
    /// Valve vendor interface: 64-byte input, output and feature reports.
    pub const VENDOR: &[u8] = &[
        0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x75, 0x08, 0x95,
        0x40, 0x09, 0x01, 0x81, 0x02, 0x95, 0x40, 0x09, 0x01, 0x91, 0x02, 0x95, 0x40, 0x09, 0x01,
        0xB1, 0x02, 0xC0,
    ];
    /// Plain 3-button relative mouse.
    pub const MOUSE: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29,
        0x03, 0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05,
        0x81, 0x03, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x75,
        0x08, 0x95, 0x03, 0x81, 0x06, 0xC0, 0xC0,
    ];
    /// Boot keyboard.
    pub const KEYBOARD: &[u8] = &[
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25,
        0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x06,
        0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xC0,
    ];
}

fn read_interface(dir: &Path) -> Option<Interface> {
    let number = read_hex(&dir.join("bInterfaceNumber"))? as u8;
    let class = read_hex(&dir.join("bInterfaceClass")).unwrap_or(3) as u8;
    let subclass = read_hex(&dir.join("bInterfaceSubClass")).unwrap_or(0) as u8;
    let protocol = read_hex(&dir.join("bInterfaceProtocol")).unwrap_or(0) as u8;
    let mut report_desc = Vec::new();
    let mut hidraw = None;
    let mut max_packet = 64;
    let mut interval_ms = 1;
    for e in fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let p = e.path();
        if name.starts_with("0003:") {
            report_desc = fs::read(p.join("report_descriptor")).unwrap_or_default();
            if let Ok(d) = fs::read_dir(p.join("hidraw"))
                && let Some(h) = d.flatten().next()
            {
                hidraw = Some(PathBuf::from("/dev").join(h.file_name()));
            }
        } else if name.starts_with("ep_8") {
            max_packet = read_hex(&p.join("wMaxPacketSize")).unwrap_or(64) as u16;
            interval_ms = read_hex(&p.join("bInterval")).unwrap_or(1).clamp(1, 255) as u8;
        }
    }
    if report_desc.is_empty() && class == HID_CLASS {
        report_desc = match number {
            0 => fallback::MOUSE.to_vec(),
            1 => fallback::KEYBOARD.to_vec(),
            _ => fallback::VENDOR.to_vec(),
        };
    }
    Some(Interface {
        number,
        class,
        subclass,
        protocol,
        report_desc,
        max_packet,
        interval_ms,
        hidraw,
    })
}

/// Find the Deck's built-in controller on the USB bus.
pub fn find() -> Option<DeckUsb> {
    for e in fs::read_dir("/sys/bus/usb/devices").ok()?.flatten() {
        let dir = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.contains(':') {
            continue;
        }
        if read_hex(&dir.join("idVendor")) != Some(VALVE as u32)
            || read_hex(&dir.join("idProduct")) != Some(DECK_PID as u32)
        {
            continue;
        }
        let mut interfaces: Vec<Interface> = fs::read_dir(&dir)
            .ok()?
            .flatten()
            .filter(|i| {
                i.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{name}:"))
            })
            .filter_map(|i| read_interface(&i.path()))
            .collect();
        interfaces.sort_by_key(|i| i.number);
        // The controller also exposes a CDC serial port (interfaces 3 and 4,
        // a debug console). Only the HID interfaces are cloned.
        let skipped = interfaces
            .iter()
            .filter(|i| i.class != HID_CLASS)
            .map(|i| (i.number, i.class))
            .collect();
        interfaces.retain(|i| i.class == HID_CLASS);
        if interfaces.is_empty() {
            continue;
        }
        return Some(DeckUsb {
            bcd_device: read_hex(&dir.join("bcdDevice")).unwrap_or(0x0100) as u16,
            manufacturer: read(&dir.join("manufacturer"))
                .unwrap_or_else(|| "Valve Software".into()),
            product: read(&dir.join("product")).unwrap_or_else(|| "Steam Deck Controller".into()),
            serial: read(&dir.join("serial")).unwrap_or_default(),
            sysfs: dir,
            interfaces,
            skipped,
        });
    }
    None
}

/// The layout used when the real controller can't be inspected. Only the
/// helper falls back to this; `run` needs the real device anyway.
pub fn default_identity() -> DeckUsb {
    let intf = |number: u8, subclass: u8, protocol: u8, d: &[u8]| Interface {
        number,
        class: 3,
        subclass,
        protocol,
        report_desc: d.to_vec(),
        max_packet: 64,
        interval_ms: 1,
        hidraw: None,
    };
    DeckUsb {
        sysfs: PathBuf::new(),
        bcd_device: 0x0300,
        manufacturer: "Valve Software".into(),
        product: "Steam Deck Controller".into(),
        serial: String::new(),
        skipped: vec![],
        interfaces: vec![
            intf(0, 0, 2, fallback::MOUSE),
            intf(1, 1, 1, fallback::KEYBOARD),
            intf(2, 0, 0, fallback::VENDOR),
        ],
    }
}

// ---------------------------------------------------------------------------
// Commands (first byte of a 64-byte feature report)

/// Commands from the PC that are passed through to the real controller.
/// Anything else is acknowledged but not forwarded, so a PC can never
/// factory-reset, recalibrate, re-serial or power off the Deck's controller,
/// or turn lizard mode (trackpad mouse) back on underneath Deck's Steam.
pub fn command_allowed(cmd: u8) -> bool {
    matches!(
        cmd,
        0x81 // clear digital mappings (lizard mode off)
        | 0x83 // get attributes
        | 0x84 // get attribute label
        | 0x87 // set settings values (IMU, trackpad modes, ...)
        | 0x89 // get settings values
        | 0x8A | 0x8B | 0x8C // get setting label / maxs / defaults
        | 0x8F // haptic pulse
        | 0xA1 // get device info
        | 0xAA | 0xAB // get trackpad calibration
        | 0xAE // get string attribute (serial, ...)
        | 0xBA // get chip id
        | 0xEA // haptic command
        | 0xEB // rumble
    )
}

// ---------------------------------------------------------------------------
// State report decoding (for the status screen and the exit combo)

pub const STATE_TYPE: u8 = 0x09;

mod bits {
    pub const R2: u32 = 0x1;
    pub const L2: u32 = 0x2;
    pub const R1: u32 = 0x4;
    pub const L1: u32 = 0x8;
    pub const Y: u32 = 0x10;
    pub const B: u32 = 0x20;
    pub const X: u32 = 0x40;
    pub const A: u32 = 0x80;
    pub const UP: u32 = 0x100;
    pub const RIGHT: u32 = 0x200;
    pub const LEFT: u32 = 0x400;
    pub const DOWN: u32 = 0x800;
    pub const VIEW: u32 = 0x1000;
    pub const STEAM: u32 = 0x2000;
    pub const MENU: u32 = 0x4000;
    pub const L5: u32 = 0x8000;
    pub const R5: u32 = 0x10000;
    pub const LPAD_TOUCH: u32 = 0x80000;
    pub const RPAD_TOUCH: u32 = 0x100000;
    pub const L3: u32 = 0x400000;
    pub const R3: u32 = 0x4000000;
    // high word
    pub const L4: u32 = 0x200;
    pub const R4: u32 = 0x400;
    pub const QAM: u32 = 0x40000;
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Touchpad {
    pub x: i16,
    pub y: i16,
    pub touched: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DeckExtras {
    pub pads: [Touchpad; 2],
    pub gyro: [i16; 3],
}

fn i16_at(r: &[u8], o: usize) -> i16 {
    i16::from_le_bytes([r[o], r[o + 1]])
}

fn u32_at(r: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([r[o], r[o + 1], r[o + 2], r[o + 3]])
}

/// Decode a Deck state report. Returns None for other report types.
pub fn decode(r: &[u8]) -> Option<(GamepadState, DeckExtras)> {
    if r.len() < 60 || r[2] != STATE_TYPE {
        return None;
    }
    let lo = u32_at(r, 8);
    let hi = u32_at(r, 12);
    let mut s = GamepadState::default();
    let map = [
        (bits::A, btn::SOUTH),
        (bits::B, btn::EAST),
        (bits::X, btn::X),
        (bits::Y, btn::Y),
        (bits::L1, btn::TL),
        (bits::R1, btn::TR),
        (bits::VIEW, btn::SELECT),
        (bits::MENU, btn::START),
        (bits::STEAM, btn::MODE),
        (bits::L3, btn::THUMBL),
        (bits::R3, btn::THUMBR),
    ];
    for (bit, b) in map {
        s.set_button(b, lo & bit != 0);
    }
    s.set_button(btn::EXTRA0, hi & bits::L4 != 0);
    s.set_button(btn::EXTRA0 + 1, lo & bits::L5 != 0);
    s.set_button(btn::EXTRA0 + 2, hi & bits::R4 != 0);
    s.set_button(btn::EXTRA0 + 3, lo & bits::R5 != 0);
    s.set_button(btn::EXTRA0 + 4, hi & bits::QAM != 0);
    let _ = (bits::L2, bits::R2); // digital trigger clicks; analog values below
    s.hat_x = (lo & bits::RIGHT != 0) as i8 - (lo & bits::LEFT != 0) as i8;
    s.hat_y = (lo & bits::DOWN != 0) as i8 - (lo & bits::UP != 0) as i8;
    // Deck sticks are y-up; the screen (like evdev) is y-down.
    let neg = |v: i16| v.saturating_neg().max(-32767);
    s.sticks = [
        i16_at(r, 48).max(-32767),
        neg(i16_at(r, 50)),
        i16_at(r, 52).max(-32767),
        neg(i16_at(r, 54)),
    ];
    s.triggers = [
        u16::from_le_bytes([r[44], r[45]]).min(32767),
        u16::from_le_bytes([r[46], r[47]]).min(32767),
    ];
    let pad = |o: usize, touched: bool| Touchpad {
        x: i16_at(r, o),
        y: neg(i16_at(r, o + 2)),
        touched,
    };
    let extras = DeckExtras {
        pads: [
            pad(16, lo & bits::LPAD_TOUCH != 0),
            pad(20, lo & bits::RPAD_TOUCH != 0),
        ],
        gyro: [i16_at(r, 30), i16_at(r, 32), i16_at(r, 34)],
    };
    Some((s, extras))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_state() {
        let mut r = [0u8; 64];
        r[0] = 1;
        r[2] = STATE_TYPE;
        r[3] = 64;
        let lo = bits::A | bits::VIEW | bits::MENU | bits::UP | bits::LPAD_TOUCH;
        r[8..12].copy_from_slice(&lo.to_le_bytes());
        r[12..16].copy_from_slice(&bits::L4.to_le_bytes());
        r[16..18].copy_from_slice(&1000i16.to_le_bytes());
        r[18..20].copy_from_slice(&2000i16.to_le_bytes());
        r[44..46].copy_from_slice(&32767u16.to_le_bytes());
        r[48..50].copy_from_slice(&(-32768i16).to_le_bytes());
        r[50..52].copy_from_slice(&32767i16.to_le_bytes());
        let (s, x) = decode(&r).unwrap();
        assert!(s.pressed(btn::SOUTH) && s.pressed(btn::SELECT) && s.pressed(btn::START));
        assert!(s.pressed(btn::EXTRA0));
        assert_eq!((s.hat_x, s.hat_y), (0, -1));
        assert_eq!(s.sticks[0], -32767);
        assert_eq!(s.sticks[1], -32767); // pushed up -> negative on screen
        assert_eq!(s.triggers[0], 32767);
        assert_eq!(
            x.pads[0],
            Touchpad {
                x: 1000,
                y: -2000,
                touched: true
            }
        );
        assert!(!x.pads[1].touched);
        r[2] = 0x04;
        assert!(decode(&r).is_none());
    }

    #[test]
    fn dangerous_commands_blocked() {
        for c in [
            0x85, 0x86, 0x8D, 0x8E, 0x9F, 0xA7, 0xA9, 0xB5, 0xBF, 0xC0, 0xCE,
        ] {
            assert!(!command_allowed(c), "0x{c:02x} must not be forwarded");
        }
        for c in [0x81, 0x83, 0x87, 0x8F, 0xAE, 0xEB] {
            assert!(command_allowed(c));
        }
    }
}
