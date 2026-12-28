//! A minimal software framebuffer: rectangles, circles and bitmap text.
//! Used for the on-Deck status screen and for generating Steam artwork, so
//! there are no GPU or font library dependencies.

use font8x8::UnicodeFonts;

pub type Rgb = u32; // 0x00RRGGBB

pub mod color {
    use super::Rgb;
    pub const BG: Rgb = 0x10141c;
    pub const PANEL: Rgb = 0x1b2230;
    pub const EDGE: Rgb = 0x2c3546;
    pub const TEXT: Rgb = 0xe8ecf2;
    pub const DIM: Rgb = 0x8a94a6;
    pub const ACCENT: Rgb = 0x4fb3ff;
    pub const GOOD: Rgb = 0x45d483;
    pub const WARN: Rgb = 0xffb84d;
    pub const BAD: Rgb = 0xff5c66;
    pub const KEY_OFF: Rgb = 0x2a3242;
}

pub struct Canvas {
    pub w: i32,
    pub h: i32,
    pub px: Vec<u32>,
}

pub fn lerp(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let ch = |s: u32| {
        let x = ((a >> s) & 0xff) as f32;
        let y = ((b >> s) & 0xff) as f32;
        ((x + (y - x) * t).round() as u32) << s
    };
    ch(16) | ch(8) | ch(0)
}

impl Canvas {
    pub fn new(w: i32, h: i32) -> Canvas {
        Canvas {
            w,
            h,
            px: vec![0; (w.max(0) * h.max(0)) as usize],
        }
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        if w != self.w || h != self.h {
            *self = Canvas::new(w, h);
        }
    }

    #[inline]
    pub fn put(&mut self, x: i32, y: i32, c: Rgb) {
        if x >= 0 && y >= 0 && x < self.w && y < self.h {
            self.px[(y * self.w + x) as usize] = c;
        }
    }

    pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = ((x + w).min(self.w), (y + h).min(self.h));
        for yy in y0..y1 {
            let row = (yy * self.w) as usize;
            self.px[row + x0 as usize..row + x1.max(x0) as usize].fill(c);
        }
    }

    pub fn frame(&mut self, x: i32, y: i32, w: i32, h: i32, t: i32, c: Rgb) {
        self.rect(x, y, w, t, c);
        self.rect(x, y + h - t, w, t, c);
        self.rect(x, y, t, h, c);
        self.rect(x + w - t, y, t, h, c);
    }

    pub fn vgradient(&mut self, top: Rgb, bottom: Rgb) {
        for y in 0..self.h {
            let c = lerp(top, bottom, y as f32 / self.h.max(1) as f32);
            self.rect(0, y, self.w, 1, c);
        }
    }

    pub fn circle(&mut self, cx: i32, cy: i32, r: i32, c: Rgb) {
        for dy in -r..=r {
            let dx = ((r * r - dy * dy) as f32).sqrt() as i32;
            self.rect(cx - dx, cy + dy, 2 * dx + 1, 1, c);
        }
    }

    pub fn ring(&mut self, cx: i32, cy: i32, r: i32, t: i32, c: Rgb) {
        let (ro, ri) = (r * r, (r - t).max(0).pow(2));
        for dy in -r..=r {
            for dx in -r..=r {
                let d = dx * dx + dy * dy;
                if d <= ro && d >= ri {
                    self.put(cx + dx, cy + dy, c);
                }
            }
        }
    }

    /// Draw text with the 8x8 font at integer `scale`. Returns the width.
    pub fn text(&mut self, x: i32, y: i32, s: &str, scale: i32, c: Rgb) -> i32 {
        let mut cx = x;
        for ch in s.chars() {
            let glyph = font8x8::BASIC_FONTS
                .get(ch)
                .or_else(|| font8x8::LATIN_FONTS.get(ch))
                .unwrap_or([0; 8]);
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..8 {
                    if bits >> col & 1 == 1 {
                        self.rect(cx + col * scale, y + row as i32 * scale, scale, scale, c);
                    }
                }
            }
            cx += 8 * scale;
        }
        cx - x
    }

    pub fn text_width(s: &str, scale: i32) -> i32 {
        s.chars().count() as i32 * 8 * scale
    }

    pub fn text_centered(&mut self, cx: i32, y: i32, s: &str, scale: i32, c: Rgb) {
        let w = Canvas::text_width(s, scale);
        self.text(cx - w / 2, y, s, scale, c);
    }

    /// Bytes in X11 ZPixmap order for a 24/32-bit little-endian visual.
    pub fn clear(&mut self, c: Rgb) {
        self.px.fill(c);
    }

    pub fn bgrx_rows(&self, y0: i32, rows: i32) -> Vec<u8> {
        let start = (y0 * self.w) as usize;
        let end = ((y0 + rows) * self.w) as usize;
        self.px[start..end]
            .iter()
            .flat_map(|p| p.to_le_bytes())
            .collect()
    }

    pub fn to_png(&self) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, self.w as u32, self.h as u32);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut wr = enc.write_header().expect("png header");
            let data: Vec<u8> = self
                .px
                .iter()
                .flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8])
                .collect();
            wr.write_image_data(&data).expect("png data");
        }
        out
    }
}
