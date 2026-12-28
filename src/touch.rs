//! A USB HID touchscreen for the second screen. Linux (hid-multitouch, or
//! hid-input under hid-steam in clone mode) and Windows drive it with their
//! built-in drivers. Touches come from the DeckJack window, already mapped to
//! the PC's picture, so a tap lands exactly where the finger is.

use crate::deck::Interface;
use crate::gud::{HEIGHT_MM, WIDTH_MM};

pub const REPORT_ID: u8 = 1;
pub const FEATURE_ID: u8 = 2;
/// One finger: the window gets touches as pointer events.
pub const MAX_CONTACTS: u8 = 1;
pub const LOGICAL_MAX: u16 = 32767;
pub const REPORT_LEN: usize = 8;

/// Physical maximum in units of 10^-2 cm (0.1 mm).
const PHYS_W: [u8; 2] = (WIDTH_MM * 10).to_le_bytes();
const PHYS_H: [u8; 2] = (HEIGHT_MM * 10).to_le_bytes();

#[rustfmt::skip]
pub const REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x0D,                     // Usage Page (Digitizers)
    0x09, 0x04,                     // Usage (Touch Screen)
    0xA1, 0x01,                     // Collection (Application)
    0x85, REPORT_ID,                //   Report ID
    0x09, 0x22,                     //   Usage (Finger)
    0xA1, 0x02,                     //   Collection (Logical)
    0x09, 0x42,                     //     Usage (Tip Switch)
    0x15, 0x00,                     //     Logical Minimum (0)
    0x25, 0x01,                     //     Logical Maximum (1)
    0x75, 0x01,                     //     Report Size (1)
    0x95, 0x01,                     //     Report Count (1)
    0x81, 0x02,                     //     Input (Data,Var,Abs)
    0x95, 0x07,                     //     Report Count (7)
    0x81, 0x03,                     //     Input (Const) padding
    0x75, 0x08,                     //     Report Size (8)
    0x95, 0x01,                     //     Report Count (1)
    0x09, 0x51,                     //     Usage (Contact Identifier)
    0x25, 0x0F,                     //     Logical Maximum (15)
    0x81, 0x02,                     //     Input (Data,Var,Abs)
    0x05, 0x01,                     //     Usage Page (Generic Desktop)
    0x26, 0xFF, 0x7F,               //     Logical Maximum (32767)
    0x75, 0x10,                     //     Report Size (16)
    0x55, 0x0E,                     //     Unit Exponent (-2)
    0x65, 0x11,                     //     Unit (SI Linear: cm)
    0x35, 0x00,                     //     Physical Minimum (0)
    0x09, 0x30,                     //     Usage (X)
    0x46, PHYS_W[0], PHYS_W[1],     //     Physical Maximum
    0x81, 0x02,                     //     Input (Data,Var,Abs)
    0x09, 0x31,                     //     Usage (Y)
    0x46, PHYS_H[0], PHYS_H[1],     //     Physical Maximum
    0x81, 0x02,                     //     Input (Data,Var,Abs)
    0xC0,                           //   End Collection
    0x05, 0x0D,                     //   Usage Page (Digitizers)
    0x55, 0x00,                     //   Unit Exponent (0)
    0x65, 0x00,                     //   Unit (None)
    0x45, 0x00,                     //   Physical Maximum (0)
    0x09, 0x54,                     //   Usage (Contact Count)
    0x25, 0x7F,                     //   Logical Maximum (127)
    0x75, 0x08,                     //   Report Size (8)
    0x95, 0x01,                     //   Report Count (1)
    0x81, 0x02,                     //   Input (Data,Var,Abs)
    0x85, FEATURE_ID,               //   Report ID
    0x09, 0x55,                     //   Usage (Contact Count Maximum)
    0x25, MAX_CONTACTS,             //   Logical Maximum
    0xB1, 0x02,                     //   Feature (Data,Var,Abs)
    0xC0,                           // End Collection
];

/// One finger's state, in touchscreen units (0..=LOGICAL_MAX).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Touch {
    pub down: bool,
    pub x: u16,
    pub y: u16,
}

impl Touch {
    pub fn encode(&self) -> [u8; REPORT_LEN] {
        let (x, y) = (self.x.min(LOGICAL_MAX), self.y.min(LOGICAL_MAX));
        let (x, y) = (x.to_le_bytes(), y.to_le_bytes());
        [
            REPORT_ID,
            self.down as u8,
            0, // contact id
            x[0],
            x[1],
            y[0],
            y[1],
            // Contact count: the lift-off report still describes one contact.
            1,
        ]
    }

    /// From a position inside a `w` x `h` area.
    pub fn at(down: bool, x: i32, y: i32, w: i32, h: i32) -> Touch {
        let scale = |v: i32, n: i32| {
            let v = v.clamp(0, (n - 1).max(0)) as i64;
            (v * LOGICAL_MAX as i64 / (n - 1).max(1) as i64) as u16
        };
        Touch {
            down,
            x: scale(x, w),
            y: scale(y, h),
        }
    }
}

/// The FunctionFS interface: HID class, one interrupt IN endpoint, 2 ms.
pub fn interface() -> Interface {
    Interface {
        number: 0,
        class: 3,
        subclass: 0,
        protocol: 0,
        report_desc: REPORT_DESCRIPTOR.to_vec(),
        max_packet: 16,
        interval_ms: 2,
        hidraw: None,
    }
}

/// The feature report holding Contact Count Maximum.
pub fn feature_report() -> [u8; 2] {
    [FEATURE_ID, MAX_CONTACTS]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Walk the descriptor's items and add up the input bits of report 1.
    #[test]
    fn descriptor_matches_report_layout() {
        let d = REPORT_DESCRIPTOR;
        let (mut i, mut size, mut count, mut id, mut bits) = (0, 0u32, 0u32, 0u8, 0u32);
        let mut depth = 0i32;
        while i < d.len() {
            let prefix = d[i];
            let n = match prefix & 3 {
                3 => 4,
                x => x as usize,
            };
            let val = d[i + 1..i + 1 + n]
                .iter()
                .rev()
                .fold(0u32, |a, b| (a << 8) | *b as u32);
            match prefix & 0xfc {
                0x74 => size = val,
                0x94 => count = val,
                0x84 => id = val as u8,
                0x80 if id == REPORT_ID => bits += size * count,
                0xa0 => depth += 1,
                0xc0 => depth -= 1,
                _ => {}
            }
            i += 1 + n;
        }
        assert_eq!(depth, 0);
        assert_eq!(1 + bits as usize / 8, REPORT_LEN);
    }

    #[test]
    fn mapping() {
        assert_eq!(
            Touch::at(true, 0, 0, 1280, 800).encode()[3..7],
            [0, 0, 0, 0]
        );
        let t = Touch::at(true, 1279, 799, 1280, 800);
        assert_eq!((t.x, t.y), (LOGICAL_MAX, LOGICAL_MAX));
        let t = Touch::at(false, 5000, -3, 1280, 800);
        assert_eq!((t.x, t.y, t.down), (LOGICAL_MAX, 0, false));
    }
}
