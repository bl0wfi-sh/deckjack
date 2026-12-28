//! The device side of GUD ("Generic USB Display"), the protocol of the Linux
//! kernel's `gud` DRM driver (drivers/gpu/drm/gud, include/drm/gud.h). With
//! it the PC sees the Deck's screen as an ordinary monitor, no PC software.
//!
//! Control requests (vendor, to our interface) describe the display and set
//! the mode; each changed rectangle then arrives on a bulk OUT endpoint,
//! announced by a SET_BUFFER request and optionally LZ4-compressed.
//!
//! This module is pure protocol: no I/O, so it is unit-testable.

pub const WIDTH: u16 = 1280;
pub const HEIGHT: u16 = 800;
/// Physical size of the Deck's 7" 16:10 panel, rounded to whole centimetres
/// so the EDID (cm) and the touchscreen (mm) agree exactly; desktops match
/// touchscreens to monitors by size.
pub const WIDTH_MM: u16 = 150;
pub const HEIGHT_MM: u16 = 90;

const MAGIC: u32 = 0x1d50_614d;
const FLAG_STATUS_ON_SET: u32 = 1;
const COMPRESSION_LZ4: u8 = 1;

pub mod req {
    pub const GET_STATUS: u8 = 0x00;
    pub const GET_DESCRIPTOR: u8 = 0x01;
    pub const GET_FORMATS: u8 = 0x40;
    pub const GET_PROPERTIES: u8 = 0x41;
    pub const GET_CONNECTORS: u8 = 0x50;
    pub const GET_CONNECTOR_PROPERTIES: u8 = 0x51;
    pub const SET_CONNECTOR_FORCE_DETECT: u8 = 0x53;
    pub const GET_CONNECTOR_STATUS: u8 = 0x54;
    pub const GET_CONNECTOR_MODES: u8 = 0x55;
    pub const GET_CONNECTOR_EDID: u8 = 0x56;
    pub const SET_BUFFER: u8 = 0x60;
    pub const SET_STATE_CHECK: u8 = 0x61;
    pub const SET_STATE_COMMIT: u8 = 0x62;
    pub const SET_CONTROLLER_ENABLE: u8 = 0x63;
    pub const SET_DISPLAY_ENABLE: u8 = 0x64;
}

mod status {
    pub const OK: u8 = 0x00;
    pub const NOT_SUPPORTED: u8 = 0x02;
    pub const PROTOCOL_ERROR: u8 = 0x03;
    pub const INVALID_PARAMETER: u8 = 0x04;
}

pub const FORMAT_RGB565: u8 = 0x40;
pub const FORMAT_XRGB8888: u8 = 0x80;

fn bytes_per_pixel(format: u8) -> u32 {
    if format == FORMAT_XRGB8888 { 4 } else { 2 }
}

/// One rectangle announced by SET_BUFFER.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Buffer {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Uncompressed length.
    pub length: u32,
    pub lz4: bool,
    /// Bytes on the wire.
    pub transfer: u32,
    pub format: u8,
}

/// What a SET request changes outside the protocol state.
#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    /// The PC turned the display on or off.
    Display(bool),
    /// Read this rectangle from the bulk endpoint next.
    Buffer(Buffer),
}

pub struct Device {
    formats: Vec<u8>,
    status: u8,
    checked_format: Option<u8>,
    format: u8,
}

fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}

/// Our one display mode, 1280x800 at 60 Hz (CVT reduced-blanking-like).
fn mode() -> [u8; 24] {
    let (h, v) = (WIDTH, HEIGHT);
    let (hs, he, ht) = (h + 48, h + 80, h + 160);
    let (vs, ve, vt) = (v + 3, v + 9, v + 23);
    let clock = ht as u32 * vt as u32 * 60 / 1000; // kHz
    let mut m = [0u8; 24];
    m[0..4].copy_from_slice(&clock.to_le_bytes());
    for (i, x) in [h, hs, he, ht, v, vs, ve, vt].iter().enumerate() {
        m[4 + 2 * i..6 + 2 * i].copy_from_slice(&x.to_le_bytes());
    }
    // +hsync, -vsync, preferred
    let flags: u32 = 1 | (1 << 3) | (1 << 10);
    m[20..24].copy_from_slice(&flags.to_le_bytes());
    m
}

/// A 128-byte EDID 1.3 block, so the PC names the monitor "DeckJack" and
/// knows its physical size.
pub fn edid() -> [u8; 128] {
    let mut e = [0u8; 128];
    e[0..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    // Manufacturer "DJK": three 5-bit letters, big endian.
    let id = |c: u8| (c - b'A' + 1) as u16;
    let mfg = (id(b'D') << 10) | (id(b'J') << 5) | id(b'K');
    e[8..10].copy_from_slice(&mfg.to_be_bytes());
    e[10..12].copy_from_slice(&0x0001u16.to_le_bytes()); // product
    e[12..16].copy_from_slice(&1u32.to_le_bytes()); // serial
    e[16] = 1; // week
    e[17] = (2026 - 1990) as u8;
    e[18] = 1; // EDID 1.3
    e[19] = 3;
    e[20] = 0x80; // digital input
    e[21] = (WIDTH_MM / 10) as u8;
    e[22] = (HEIGHT_MM / 10) as u8;
    e[23] = 120; // gamma 2.2
    e[24] = 0x0a; // RGB colour, preferred timing in the first descriptor
    // sRGB chromaticity.
    e[25..35].copy_from_slice(&[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]);
    // No established timings; standard timings unused.
    for i in 0..8 {
        e[38 + 2 * i] = 1;
        e[39 + 2 * i] = 1;
    }
    // Detailed timing descriptor from our mode.
    let m = mode();
    let clock_10khz = (u32le(&m, 0) / 10) as u16;
    let g = |i: usize| u16le(&m, 4 + 2 * i);
    let (h, hs, he, ht, v, vs, ve, vt) = (g(0), g(1), g(2), g(3), g(4), g(5), g(6), g(7));
    let (hblank, vblank) = (ht - h, vt - v);
    let (hfp, hsw, vfp, vsw) = (hs - h, he - hs, vs - v, ve - vs);
    let d = &mut e[54..72];
    d[0..2].copy_from_slice(&clock_10khz.to_le_bytes());
    d[2] = h as u8;
    d[3] = hblank as u8;
    d[4] = (((h >> 8) as u8) << 4) | (hblank >> 8) as u8;
    d[5] = v as u8;
    d[6] = vblank as u8;
    d[7] = (((v >> 8) as u8) << 4) | (vblank >> 8) as u8;
    d[8] = hfp as u8;
    d[9] = hsw as u8;
    d[10] = (((vfp & 0xf) as u8) << 4) | (vsw & 0xf) as u8;
    d[11] = (((hfp >> 8) as u8) << 6)
        | (((hsw >> 8) as u8) << 4)
        | (((vfp >> 4) as u8) << 2)
        | (vsw >> 4) as u8;
    d[12] = WIDTH_MM as u8;
    d[13] = HEIGHT_MM as u8;
    d[14] = (((WIDTH_MM >> 8) as u8) << 4) | (HEIGHT_MM >> 8) as u8;
    d[17] = 0x1a; // digital separate sync, +hsync, -vsync
    // Monitor name.
    let n = &mut e[72..90];
    n[3] = 0xfc;
    let name = b"DeckJack\n   ";
    n[5..5 + name.len()].copy_from_slice(name);
    // Two dummy descriptors.
    e[93] = 0x10;
    e[111] = 0x10;
    e[126] = 0; // no extensions
    let sum: u8 = e[..127].iter().fold(0u8, |a, b| a.wrapping_add(*b));
    e[127] = 0u8.wrapping_sub(sum);
    e
}

impl Device {
    /// With `deep_color` the PC may send 32-bit pixels; otherwise only
    /// RGB565, which halves the bandwidth (the PC converts).
    pub fn new(deep_color: bool) -> Device {
        Device {
            formats: if deep_color {
                vec![FORMAT_XRGB8888, FORMAT_RGB565]
            } else {
                vec![FORMAT_RGB565]
            },
            status: status::OK,
            checked_format: None,
            format: FORMAT_RGB565,
        }
    }

    #[cfg(test)]
    pub fn format(&self) -> u8 {
        self.format
    }

    /// Answer an IN request. `None` means stall; the PC then asks
    /// GET_STATUS for the reason.
    pub fn get(&mut self, request: u8, _value: u16) -> Option<Vec<u8>> {
        if request == req::GET_STATUS {
            return Some(vec![self.status]);
        }
        self.status = status::OK;
        let data = match request {
            req::GET_DESCRIPTOR => {
                let mut d = Vec::with_capacity(30);
                d.extend_from_slice(&MAGIC.to_le_bytes());
                d.push(1); // protocol version
                d.extend_from_slice(&FLAG_STATUS_ON_SET.to_le_bytes());
                d.push(COMPRESSION_LZ4);
                d.extend_from_slice(&0u32.to_le_bytes()); // max buffer: whole frame
                for x in [WIDTH, WIDTH, HEIGHT, HEIGHT] {
                    d.extend_from_slice(&(x as u32).to_le_bytes());
                }
                d
            }
            req::GET_FORMATS => self.formats.clone(),
            req::GET_PROPERTIES | req::GET_CONNECTOR_PROPERTIES => Vec::new(),
            // One built-in panel, no hotplug.
            req::GET_CONNECTORS => vec![0, 0, 0, 0, 0],
            req::GET_CONNECTOR_STATUS => vec![1], // connected
            req::GET_CONNECTOR_MODES => mode().to_vec(),
            req::GET_CONNECTOR_EDID => edid().to_vec(),
            _ => {
                self.status = status::NOT_SUPPORTED;
                return None;
            }
        };
        Some(data)
    }

    /// Handle an OUT request whose data stage (possibly empty) has been read.
    /// The PC follows every SET with GET_STATUS (FLAG_STATUS_ON_SET).
    pub fn set(&mut self, request: u8, data: &[u8]) -> Effect {
        let (st, effect) = self.apply(request, data);
        self.status = st;
        effect
    }

    fn apply(&mut self, request: u8, data: &[u8]) -> (u8, Effect) {
        use status::*;
        match request {
            req::SET_CONNECTOR_FORCE_DETECT => (OK, Effect::None),
            req::SET_STATE_CHECK => {
                if data.len() < 26 {
                    return (PROTOCOL_ERROR, Effect::None);
                }
                let (h, v) = (u16le(data, 4), u16le(data, 12));
                let (format, connector) = (data[24], data[25]);
                if h != WIDTH || v != HEIGHT || connector != 0 || !self.formats.contains(&format) {
                    return (INVALID_PARAMETER, Effect::None);
                }
                self.checked_format = Some(format);
                (OK, Effect::None)
            }
            req::SET_STATE_COMMIT => {
                if let Some(f) = self.checked_format {
                    self.format = f;
                }
                (OK, Effect::None)
            }
            req::SET_CONTROLLER_ENABLE => (OK, Effect::None),
            req::SET_DISPLAY_ENABLE => match data.first() {
                Some(&on) => (OK, Effect::Display(on != 0)),
                None => (PROTOCOL_ERROR, Effect::None),
            },
            req::SET_BUFFER => {
                if data.len() < 25 {
                    return (PROTOCOL_ERROR, Effect::None);
                }
                let b = Buffer {
                    x: u32le(data, 0),
                    y: u32le(data, 4),
                    width: u32le(data, 8),
                    height: u32le(data, 12),
                    length: u32le(data, 16),
                    lz4: data[20] & COMPRESSION_LZ4 != 0,
                    transfer: if data[20] & COMPRESSION_LZ4 != 0 {
                        u32le(data, 21)
                    } else {
                        u32le(data, 16)
                    },
                    format: self.format,
                };
                let fits = b.width > 0
                    && b.height > 0
                    && b.x.checked_add(b.width).is_some_and(|r| r <= WIDTH as u32)
                    && b.y
                        .checked_add(b.height)
                        .is_some_and(|r| r <= HEIGHT as u32);
                let sized = fits
                    && b.length == b.width * b.height * bytes_per_pixel(b.format)
                    && b.transfer > 0
                    && b.transfer <= b.length
                    && data[20] & !COMPRESSION_LZ4 == 0;
                if !sized {
                    return (INVALID_PARAMETER, Effect::None);
                }
                (OK, Effect::Buffer(b))
            }
            _ => (NOT_SUPPORTED, Effect::None),
        }
    }
}

/// Copy a received rectangle into a 0x00RRGGBB framebuffer `fb_w` wide.
pub fn blit(fb: &mut [u32], fb_w: usize, b: &Buffer, pixels: &[u8]) {
    let (x, y, w, h) = (
        b.x as usize,
        b.y as usize,
        b.width as usize,
        b.height as usize,
    );
    let bpp = bytes_per_pixel(b.format) as usize;
    for row in 0..h {
        let src = &pixels[row * w * bpp..(row + 1) * w * bpp];
        let dst = &mut fb[(y + row) * fb_w + x..(y + row) * fb_w + x + w];
        if bpp == 4 {
            for (d, s) in dst.iter_mut().zip(src.chunks_exact(4)) {
                *d = u32::from_le_bytes([s[0], s[1], s[2], 0]);
            }
        } else {
            for (d, s) in dst.iter_mut().zip(src.chunks_exact(2)) {
                let p = u16::from_le_bytes([s[0], s[1]]) as u32;
                let (r, g, b) = ((p >> 11) & 0x1f, (p >> 5) & 0x3f, p & 0x1f);
                // Replicate high bits so white stays white.
                let (r, g, b) = (
                    (r << 3) | (r >> 2),
                    (g << 2) | (g >> 4),
                    (b << 3) | (b >> 2),
                );
                *d = (r << 16) | (g << 8) | b;
            }
        }
    }
}

/// Decompress (if needed) a received transfer into `out` (resized to fit).
pub fn unpack(b: &Buffer, wire: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
    out.resize(b.length as usize, 0);
    if !b.lz4 {
        if wire.len() != b.length as usize {
            return Err(format!("got {} of {} bytes", wire.len(), b.length));
        }
        out.copy_from_slice(wire);
        return Ok(());
    }
    match lz4_flex::block::decompress_into(wire, out) {
        Ok(n) if n == b.length as usize => Ok(()),
        Ok(n) => Err(format!("lz4: {n} of {} bytes", b.length)),
        Err(e) => Err(format!("lz4: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_matches_kernel_layout() {
        let mut d = Device::new(false);
        let desc = d.get(req::GET_DESCRIPTOR, 0).unwrap();
        // struct gud_display_descriptor_req is packed: 4+1+4+1+4+4*4.
        assert_eq!(desc.len(), 30);
        assert_eq!(u32le(&desc, 0), MAGIC);
        assert_eq!(desc[4], 1);
        assert_eq!(u32le(&desc, 14), 1280);
        assert_eq!(u32le(&desc, 26), 800);
        assert_eq!(d.get(req::GET_CONNECTORS, 0).unwrap().len(), 5);
        assert_eq!(d.get(req::GET_CONNECTOR_MODES, 0).unwrap().len(), 24);
        assert_eq!(d.get(0x99, 0), None);
        assert_eq!(d.get(req::GET_STATUS, 0), Some(vec![status::NOT_SUPPORTED]));
    }

    #[test]
    fn edid_is_valid() {
        let e = edid();
        assert_eq!(&e[0..8], &[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        assert_eq!(e.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);
        // Pixel clock and active size decode back to our mode.
        let clock = u16::from_le_bytes([e[54], e[55]]) as u32 * 10;
        assert_eq!(clock, u32le(&mode(), 0) / 10 * 10);
        assert_eq!(e[56] as u16 | ((e[58] as u16 >> 4) << 8), WIDTH);
        assert_eq!(e[59] as u16 | ((e[61] as u16 >> 4) << 8), HEIGHT);
        assert_eq!(&e[77..85], b"DeckJack");
    }

    fn state(format: u8) -> Vec<u8> {
        let mut s = mode().to_vec();
        s.push(format);
        s.push(0);
        s
    }

    fn set_buffer(x: u32, y: u32, w: u32, h: u32, len: u32, lz4: Option<u32>) -> Vec<u8> {
        let mut d = Vec::new();
        for v in [x, y, w, h, len] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d.push(lz4.is_some() as u8);
        d.extend_from_slice(&lz4.unwrap_or(0).to_le_bytes());
        d
    }

    #[test]
    fn mode_set_and_buffers() {
        let mut d = Device::new(true);
        assert_eq!(
            d.set(req::SET_STATE_CHECK, &state(FORMAT_XRGB8888)),
            Effect::None
        );
        assert_eq!(d.get(req::GET_STATUS, 0), Some(vec![0]));
        d.set(req::SET_STATE_COMMIT, &[]);
        assert_eq!(d.format(), FORMAT_XRGB8888);
        assert_eq!(d.set(req::SET_DISPLAY_ENABLE, &[1]), Effect::Display(true));

        let b = d.set(req::SET_BUFFER, &set_buffer(10, 20, 4, 2, 32, None));
        assert!(matches!(
            b,
            Effect::Buffer(Buffer {
                transfer: 32,
                lz4: false,
                ..
            })
        ));
        // Out of bounds, wrong length: rejected with a status.
        d.set(req::SET_BUFFER, &set_buffer(1279, 0, 2, 1, 8, None));
        assert_eq!(
            d.get(req::GET_STATUS, 0),
            Some(vec![status::INVALID_PARAMETER])
        );
        d.set(req::SET_BUFFER, &set_buffer(0, 0, 2, 1, 9, None));
        assert_eq!(
            d.get(req::GET_STATUS, 0),
            Some(vec![status::INVALID_PARAMETER])
        );
        // A format we didn't offer.
        let mut d16 = Device::new(false);
        d16.set(req::SET_STATE_CHECK, &state(FORMAT_XRGB8888));
        assert_eq!(
            d16.get(req::GET_STATUS, 0),
            Some(vec![status::INVALID_PARAMETER])
        );
    }

    #[test]
    fn pixels_and_lz4() {
        let b = Buffer {
            x: 1,
            y: 1,
            width: 2,
            height: 1,
            length: 4,
            lz4: false,
            transfer: 4,
            format: FORMAT_RGB565,
        };
        let mut fb = vec![0u32; 9];
        blit(&mut fb, 3, &b, &[0xff, 0xff, 0x00, 0xf8]); // white, red
        assert_eq!(&fb[4..6], &[0xffffff, 0xff0000]);

        let raw: Vec<u8> = (0..4096u32).map(|i| (i / 64) as u8).collect();
        let packed = lz4_flex::block::compress(&raw);
        let b = Buffer {
            length: raw.len() as u32,
            lz4: true,
            transfer: packed.len() as u32,
            ..b
        };
        let mut out = Vec::new();
        unpack(&b, &packed, &mut out).unwrap();
        assert_eq!(out, raw);
        assert!(unpack(&b, &packed[..packed.len() - 3], &mut out).is_err());
    }
}
