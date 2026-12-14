//! FunctionFS: implement the cloned controller's USB interfaces in userspace.
//!
//! The kernel's f_hid can't answer GET_REPORT for feature reports properly,
//! and Steam on the PC talks to the controller almost entirely through
//! feature reports (serial number, settings, haptics). With FunctionFS every
//! control request for our interfaces comes to us on ep0, so we can relay
//! them to the real controller.

use crate::deck::Interface;

const DESCRIPTORS_MAGIC_V2: u32 = 3;
const STRINGS_MAGIC: u32 = 2;
const HAS_FS_DESC: u32 = 1;
const HAS_HS_DESC: u32 = 2;
const HAS_SS_DESC: u32 = 4;

pub const EVENT_SIZE: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventType {
    Bind,
    Unbind,
    Enable,
    Disable,
    Setup,
    Suspend,
    Resume,
    Unknown(u8),
}

impl From<u8> for EventType {
    fn from(v: u8) -> Self {
        match v {
            0 => EventType::Bind,
            1 => EventType::Unbind,
            2 => EventType::Enable,
            3 => EventType::Disable,
            4 => EventType::Setup,
            5 => EventType::Suspend,
            6 => EventType::Resume,
            x => EventType::Unknown(x),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    pub fn parse(b: &[u8]) -> Setup {
        Setup {
            request_type: b[0],
            request: b[1],
            value: u16::from_le_bytes([b[2], b[3]]),
            index: u16::from_le_bytes([b[4], b[5]]),
            length: u16::from_le_bytes([b[6], b[7]]),
        }
    }

    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }
}

/// USB high/super-speed bInterval (2^(n-1) microframes) for an interval in ms.
fn hs_interval(ms: u8) -> u8 {
    let uframes = (ms as u32).max(1) * 8;
    (32 - uframes.leading_zeros()) as u8 // log2(uframes) + 1, for powers of two
}

fn hid_descriptor(report_len: usize) -> [u8; 9] {
    let l = (report_len as u16).to_le_bytes();
    [9, 0x21, 0x11, 0x01, 0, 1, 0x22, l[0], l[1]]
}

pub fn hid_class_descriptor(intf: &Interface) -> [u8; 9] {
    hid_descriptor(intf.report_desc.len())
}

/// Descriptor blob for ep0: one HID interface with one interrupt-IN
/// endpoint per cloned interface, at full, high and super speed.
/// Endpoint files appear as ep1, ep2, ... in interface order.
pub fn descriptors(intfs: &[Interface]) -> Vec<u8> {
    let mut fs = Vec::new();
    let mut hs = Vec::new();
    let mut ss = Vec::new();
    for (i, intf) in intfs.iter().enumerate() {
        let iface = [
            9,
            4,
            i as u8,
            0,
            1,
            intf.class,
            intf.subclass,
            intf.protocol,
            0,
        ];
        let hid = hid_class_descriptor(intf);
        let mp = intf.max_packet.to_le_bytes();
        let addr = 0x81 + i as u8;
        let ep = |interval: u8| [7u8, 5, addr, 3, mp[0], mp[1], interval];
        for (out, interval) in [
            (&mut fs, intf.interval_ms),
            (&mut hs, hs_interval(intf.interval_ms)),
            (&mut ss, hs_interval(intf.interval_ms)),
        ] {
            out.extend_from_slice(&iface);
            out.extend_from_slice(&hid);
            out.extend_from_slice(&ep(interval));
        }
        // SuperSpeed endpoint companion: no bursts, max packet per interval.
        ss.extend_from_slice(&[6, 0x30, 0, 0, mp[0], mp[1]]);
    }
    let n = intfs.len() as u32;
    let mut out = Vec::new();
    let body_len = 4 * 3 + 4 * 3 + fs.len() + hs.len() + ss.len();
    out.extend_from_slice(&DESCRIPTORS_MAGIC_V2.to_le_bytes());
    out.extend_from_slice(&(body_len as u32).to_le_bytes());
    out.extend_from_slice(&(HAS_FS_DESC | HAS_HS_DESC | HAS_SS_DESC).to_le_bytes());
    out.extend_from_slice(&(3 * n).to_le_bytes());
    out.extend_from_slice(&(3 * n).to_le_bytes());
    out.extend_from_slice(&(4 * n).to_le_bytes());
    out.extend_from_slice(&fs);
    out.extend_from_slice(&hs);
    out.extend_from_slice(&ss);
    debug_assert_eq!(out.len(), body_len);
    out
}

/// Empty string table (no interface strings).
pub fn strings() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&STRINGS_MAGIC.to_le_bytes());
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

// HID class requests
pub const GET_REPORT: u8 = 0x01;
pub const GET_IDLE: u8 = 0x02;
pub const GET_PROTOCOL: u8 = 0x03;
pub const SET_REPORT: u8 = 0x09;
pub const SET_IDLE: u8 = 0x0A;
pub const SET_PROTOCOL: u8 = 0x0B;
pub const REPORT_TYPE_INPUT: u8 = 1;
pub const REPORT_TYPE_FEATURE: u8 = 3;

/// What to do with a control request.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Send these bytes (IN request), truncated to wLength.
    Reply(Vec<u8>),
    /// Accept the OUT data stage (or zero-length status) and ignore it.
    Ack,
    /// GET_REPORT(feature) on the controller interface: relay to the device.
    GetFeature,
    /// GET_REPORT(input): send the latest input report.
    GetInput,
    /// SET_REPORT(feature) on the controller interface: read the data stage
    /// and relay it to the device.
    SetFeature,
    Stall,
}

/// Decide how to answer a control request. Pure, so it's unit-testable.
pub fn route(s: &Setup, intfs: &[Interface], controller_index: usize) -> Action {
    let intf_idx = (s.index & 0xff) as usize;
    let Some(intf) = intfs.get(intf_idx) else {
        return Action::Stall;
    };
    let kind = s.request_type & 0x60; // 0 standard, 0x20 class
    match (kind, s.request) {
        // Standard GET_DESCRIPTOR addressed to the interface.
        (0x00, 0x06) if s.is_in() => match (s.value >> 8) as u8 {
            0x22 => Action::Reply(intf.report_desc.clone()),
            0x21 => Action::Reply(hid_class_descriptor(intf).to_vec()),
            _ => Action::Stall,
        },
        (0x20, GET_REPORT) => {
            let report_type = (s.value >> 8) as u8;
            match report_type {
                REPORT_TYPE_FEATURE if intf_idx == controller_index => Action::GetFeature,
                REPORT_TYPE_INPUT if intf_idx == controller_index => Action::GetInput,
                _ => Action::Reply(vec![0; s.length as usize]),
            }
        }
        (0x20, SET_REPORT) => {
            if (s.value >> 8) as u8 == REPORT_TYPE_FEATURE && intf_idx == controller_index {
                Action::SetFeature
            } else {
                Action::Ack
            }
        }
        (0x20, GET_IDLE) => Action::Reply(vec![0]),
        (0x20, GET_PROTOCOL) => Action::Reply(vec![1]), // report protocol
        (0x20, SET_IDLE | SET_PROTOCOL) => Action::Ack,
        _ => Action::Stall,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deck;

    fn intfs() -> Vec<Interface> {
        deck::default_identity().interfaces
    }

    #[test]
    fn descriptor_blob_is_consistent() {
        let i = intfs();
        let b = descriptors(&i);
        let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
        assert_eq!(len, b.len());
        // Walk every descriptor after the 24-byte header.
        let (mut p, mut count) = (24, 0);
        while p < b.len() {
            assert!(b[p] > 0);
            p += b[p] as usize;
            count += 1;
        }
        assert_eq!(p, b.len());
        assert_eq!(count, 3 * 3 + 3 * 3 + 4 * 3);
    }

    #[test]
    fn hs_intervals() {
        assert_eq!(hs_interval(1), 4); // 8 uframes = 1 ms
        assert_eq!(hs_interval(4), 6); // 32 uframes = 4 ms
        assert_eq!(hs_interval(8), 7);
    }

    #[test]
    fn routing() {
        let i = intfs();
        let s = |rt, r, v, idx, len| Setup {
            request_type: rt,
            request: r,
            value: v,
            index: idx,
            length: len,
        };
        assert_eq!(
            route(&s(0x81, 6, 0x2200, 2, 255), &i, 2),
            Action::Reply(deck::fallback::VENDOR.to_vec())
        );
        assert_eq!(
            route(&s(0xA1, GET_REPORT, 0x0300, 2, 64), &i, 2),
            Action::GetFeature
        );
        assert_eq!(
            route(&s(0x21, SET_REPORT, 0x0300, 2, 64), &i, 2),
            Action::SetFeature
        );
        assert_eq!(
            route(&s(0x21, SET_REPORT, 0x0300, 0, 64), &i, 2),
            Action::Ack
        );
        assert_eq!(route(&s(0x21, SET_IDLE, 0, 1, 0), &i, 2), Action::Ack);
        assert_eq!(route(&s(0x81, 6, 0x2200, 7, 255), &i, 2), Action::Stall);
    }
}
