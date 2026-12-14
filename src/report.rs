//! The gamepad state we forward, and its USB HID encoding.
//!
//! The PC sees a plain HID gamepad. Its descriptor is chosen so that the
//! Linux `hid-input` driver on the PC produces the same evdev codes the Deck
//! side reads (BTN_SOUTH.., ABS_X.., ABS_Z/ABS_RZ for triggers), which means
//! SDL and Steam on the PC can guess a sensible layout without a mapping.

/// HID report descriptor for the generic gamepad.
///
/// Report layout (17 bytes, no report ID):
///   bytes 0..4   32 buttons (usage 1..32)
///   byte  4      hat switch in the low nibble (0..7, 8 = centred), pad
///   bytes 5..13  X, Y, Rx, Ry as i16 LE (-32767..32767)
///   bytes 13..17 Z, Rz (left/right trigger) as u16 LE (0..32767)
pub const REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x05, // Usage (Game Pad)
    0xA1, 0x01, // Collection (Application)
    // -- 32 buttons
    0x05, 0x09, //   Usage Page (Button)
    0x19, 0x01, //   Usage Minimum (1)
    0x29, 0x20, //   Usage Maximum (32)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x01, //   Logical Maximum (1)
    0x75, 0x01, //   Report Size (1)
    0x95, 0x20, //   Report Count (32)
    0x81, 0x02, //   Input (Data,Var,Abs)
    // -- hat switch
    0x05, 0x01, //   Usage Page (Generic Desktop)
    0x09, 0x39, //   Usage (Hat switch)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x07, //   Logical Maximum (7)
    0x35, 0x00, //   Physical Minimum (0)
    0x46, 0x3B, 0x01, // Physical Maximum (315)
    0x65, 0x14, //   Unit (Degrees)
    0x75, 0x04, //   Report Size (4)
    0x95, 0x01, //   Report Count (1)
    0x81, 0x42, //   Input (Data,Var,Abs,Null)
    0x65, 0x00, //   Unit (None)
    0x45, 0x00, //   Physical Maximum (0)
    0x75, 0x04, //   Report Size (4)
    0x95, 0x01, //   Report Count (1)
    0x81, 0x03, //   Input (Const) - padding
    // -- sticks
    0x09, 0x30, //   Usage (X)
    0x09, 0x31, //   Usage (Y)
    0x09, 0x33, //   Usage (Rx)
    0x09, 0x34, //   Usage (Ry)
    0x16, 0x01, 0x80, // Logical Minimum (-32767)
    0x26, 0xFF, 0x7F, // Logical Maximum (32767)
    0x75, 0x10, //   Report Size (16)
    0x95, 0x04, //   Report Count (4)
    0x81, 0x02, //   Input (Data,Var,Abs)
    // -- triggers
    0x09, 0x32, //   Usage (Z)
    0x09, 0x35, //   Usage (Rz)
    0x15, 0x00, //   Logical Minimum (0)
    0x26, 0xFF, 0x7F, // Logical Maximum (32767)
    0x75, 0x10, //   Report Size (16)
    0x95, 0x02, //   Report Count (2)
    0x81, 0x02, //   Input (Data,Var,Abs)
    0xC0, // End Collection
];

pub const REPORT_LEN: usize = 17;

/// Button bit indices. Bits 0..15 line up with Linux BTN_GAMEPAD + n
/// (BTN_SOUTH = 0x130), which is exactly what `hid-input` on the PC produces
/// for button usages 1..16 of a gamepad. Bits 16..31 become
/// BTN_TRIGGER_HAPPY1..16 on the PC.
pub mod btn {
    pub const SOUTH: u32 = 0; // A
    pub const EAST: u32 = 1; // B
    pub const X: u32 = 3; // Linux BTN_X (xpad/Steam use it for the Xbox X button)
    pub const Y: u32 = 4; // Linux BTN_Y
    pub const TL: u32 = 6;
    pub const TR: u32 = 7;
    pub const SELECT: u32 = 10;
    pub const START: u32 = 11;
    pub const MODE: u32 = 12;
    pub const THUMBL: u32 = 13;
    pub const THUMBR: u32 = 14;
    pub const EXTRA0: u32 = 16;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GamepadState {
    pub buttons: u32,
    /// D-pad, -1/0/1 on each axis (x: right positive, y: down positive).
    pub hat_x: i8,
    pub hat_y: i8,
    /// LX, LY, RX, RY in -32767..=32767 (y down positive, like evdev).
    pub sticks: [i16; 4],
    /// LT, RT in 0..=32767.
    pub triggers: [u16; 2],
}

impl GamepadState {
    pub fn pressed(&self, bit: u32) -> bool {
        self.buttons & (1 << bit) != 0
    }

    pub fn set_button(&mut self, bit: u32, down: bool) {
        if bit < 32 {
            if down {
                self.buttons |= 1 << bit;
            } else {
                self.buttons &= !(1 << bit);
            }
        }
    }

    fn hat_value(&self) -> u8 {
        match (self.hat_x.signum(), self.hat_y.signum()) {
            (0, -1) => 0,
            (1, -1) => 1,
            (1, 0) => 2,
            (1, 1) => 3,
            (0, 1) => 4,
            (-1, 1) => 5,
            (-1, 0) => 6,
            (-1, -1) => 7,
            _ => 8, // centred (null state)
        }
    }

    pub fn encode(&self) -> [u8; REPORT_LEN] {
        let mut r = [0u8; REPORT_LEN];
        r[0..4].copy_from_slice(&self.buttons.to_le_bytes());
        r[4] = self.hat_value();
        for (i, v) in self.sticks.iter().enumerate() {
            let v = (*v).max(-32767);
            r[5 + i * 2..7 + i * 2].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in self.triggers.iter().enumerate() {
            let v = (*v).min(32767);
            r[13 + i * 2..15 + i * 2].copy_from_slice(&v.to_le_bytes());
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Walk the descriptor's main items and add up the input bits.
    #[test]
    fn descriptor_matches_report_len() {
        let d = REPORT_DESCRIPTOR;
        let (mut i, mut size, mut count, mut bits) = (0, 0u32, 0u32, 0u32);
        while i < d.len() {
            let prefix = d[i];
            let len = match prefix & 0x3 {
                3 => 4,
                n => n as usize,
            };
            let mut val = 0u32;
            for k in 0..len {
                val |= (d[i + 1 + k] as u32) << (8 * k);
            }
            match prefix & 0xFC {
                0x74 => size = val,
                0x94 => count = val,
                0x80 => bits += size * count,
                _ => {}
            }
            i += 1 + len;
        }
        assert_eq!(bits as usize, REPORT_LEN * 8);
    }

    #[test]
    fn encode_layout() {
        let mut s = GamepadState::default();
        s.set_button(btn::SOUTH, true);
        s.set_button(btn::START, true);
        s.hat_x = 1;
        s.hat_y = -1;
        s.sticks = [-32768, 32767, 0, 1];
        s.triggers = [40000, 100];
        let r = s.encode();
        assert_eq!(&r[0..4], &[0x01, 0x08, 0, 0]);
        assert_eq!(r[4], 1);
        assert_eq!(i16::from_le_bytes([r[5], r[6]]), -32767);
        assert_eq!(i16::from_le_bytes([r[7], r[8]]), 32767);
        assert_eq!(u16::from_le_bytes([r[13], r[14]]), 32767);
        assert_eq!(u16::from_le_bytes([r[15], r[16]]), 100);
        assert_eq!(GamepadState::default().encode()[4], 8);
    }
}
