//! The on-Deck status screen. Drawn in software and pushed to an X11 window
//! (Game Mode's gamescope runs games under Xwayland). If no display is
//! available the bridge simply runs headless.

#![allow(clippy::too_many_arguments)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, ImageFormat, PropMode,
    WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

use crate::canvas::{Canvas, color};
use crate::deck::DeckExtras;
use crate::gadget::Mode;
use crate::report::{GamepadState, btn};

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Starting,
    /// A setup problem the user must fix; title + explanation.
    Problem(String, String),
    WaitingForPc,
    Connected,
    Stopping,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UiState {
    pub phase: Phase,
    pub source: Option<String>,
    pub pad: GamepadState,
    pub exit_hold: f32,
    pub reports: u64,
    pub usb_state: String,
    pub mode: Mode,
    /// Clone mode: trackpads and gyro from the raw reports.
    pub extras: Option<DeckExtras>,
}

impl Default for UiState {
    fn default() -> Self {
        UiState {
            phase: Phase::Starting,
            source: None,
            pad: GamepadState::default(),
            exit_hold: 0.0,
            reports: 0,
            usb_state: String::new(),
            mode: Mode::Clone,
            extras: None,
        }
    }
}

pub type Shared = Arc<Mutex<UiState>>;

// ---------------------------------------------------------------------------
// Drawing

struct Px {
    s: f32,
}

impl Px {
    fn v(&self, n: i32) -> i32 {
        (n as f32 * self.s).round() as i32
    }
    fn t(&self, n: i32) -> i32 {
        ((n as f32 * self.s).round() as i32).max(1)
    }
}

fn wrap(text: &str, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split_whitespace() {
            if !line.is_empty() && line.len() + 1 + word.len() > max_chars {
                out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        out.push(line);
    }
    out
}

fn key(c: &mut Canvas, x: i32, y: i32, w: i32, h: i32, on: bool, label: &str, p: &Px) {
    c.rect(x, y, w, h, if on { color::ACCENT } else { color::KEY_OFF });
    let sc = p.t(2);
    let tw = Canvas::text_width(label, sc);
    c.text(
        x + (w - tw) / 2,
        y + (h - 8 * sc) / 2,
        label,
        sc,
        if on { color::BG } else { color::DIM },
    );
}

fn round_key(c: &mut Canvas, x: i32, y: i32, r: i32, on: bool, label: &str, p: &Px) {
    c.circle(x, y, r, if on { color::ACCENT } else { color::KEY_OFF });
    let sc = p.t(3);
    c.text_centered(
        x,
        y - 4 * sc,
        label,
        sc,
        if on { color::BG } else { color::TEXT },
    );
}

fn stick(c: &mut Canvas, x: i32, y: i32, r: i32, sx: i16, sy: i16, pressed: bool, p: &Px) {
    c.circle(x, y, r, color::PANEL);
    c.ring(x, y, r, p.t(3), color::EDGE);
    let dx = (sx as f32 / 32767.0 * (r - p.v(22)) as f32) as i32;
    let dy = (sy as f32 / 32767.0 * (r - p.v(22)) as f32) as i32;
    c.circle(
        x + dx,
        y + dy,
        p.v(22),
        if pressed { color::ACCENT } else { color::TEXT },
    );
}

fn trigger(c: &mut Canvas, x: i32, y: i32, w: i32, h: i32, v: u16, label: &str, p: &Px) {
    c.rect(x, y, w, h, color::KEY_OFF);
    let fill = (w as f32 * v as f32 / 32767.0) as i32;
    c.rect(x, y, fill, h, color::ACCENT);
    let sc = p.t(2);
    c.text(x + p.v(8), y + (h - 8 * sc) / 2, label, sc, color::TEXT);
}

pub fn draw(c: &mut Canvas, st: &UiState) {
    let p = Px {
        s: (c.w as f32 / 1280.0).min(c.h as f32 / 800.0),
    };
    c.vgradient(color::BG, 0x0b0e14);

    // Header
    c.text(p.v(48), p.v(40), "DECKJACK", p.t(5), color::TEXT);
    c.text(
        p.v(50),
        p.v(92),
        match st.mode {
            Mode::Clone => "Steam Deck controller over USB",
            Mode::Generic => "Steam Deck -> generic USB gamepad",
        },
        p.t(2),
        color::DIM,
    );
    let (label, col) = match &st.phase {
        Phase::Starting => ("STARTING", color::DIM),
        Phase::Problem(..) => ("NEEDS ATTENTION", color::BAD),
        Phase::WaitingForPc => ("WAITING FOR PC", color::WARN),
        Phase::Connected => ("CONNECTED", color::GOOD),
        Phase::Stopping => ("STOPPING", color::DIM),
    };
    let sc = p.t(3);
    let tw = Canvas::text_width(label, sc);
    let rx = c.w - p.v(48) - tw;
    c.circle(rx - p.v(22), p.v(52), p.v(9), col);
    c.text(rx, p.v(40), label, sc, col);

    if let Phase::Problem(title, body) = &st.phase {
        let (x, y, w, h) = (p.v(120), p.v(170), c.w - p.v(240), p.v(470));
        c.rect(x, y, w, h, color::PANEL);
        c.frame(x, y, w, h, p.t(2), color::BAD);
        c.text(x + p.v(40), y + p.v(40), title, p.t(4), color::TEXT);
        let sc = p.t(2);
        let max_chars = ((w - p.v(80)) / (8 * sc)).max(10) as usize;
        for (i, line) in wrap(body, max_chars).iter().enumerate() {
            c.text(
                x + p.v(40),
                y + p.v(110) + i as i32 * 14 * sc,
                line,
                sc,
                color::TEXT,
            );
        }
        c.text_centered(
            c.w / 2,
            c.h - p.v(70),
            "Press B to exit",
            p.t(3),
            color::DIM,
        );
        return;
    }

    let pad = &st.pad;
    let on = |b| pad.pressed(b);

    // Triggers + bumpers
    trigger(
        c,
        p.v(140),
        p.v(150),
        p.v(320),
        p.v(34),
        pad.triggers[0],
        "L2",
        &p,
    );
    trigger(
        c,
        p.v(820),
        p.v(150),
        p.v(320),
        p.v(34),
        pad.triggers[1],
        "R2",
        &p,
    );
    key(
        c,
        p.v(140),
        p.v(196),
        p.v(320),
        p.v(34),
        on(btn::TL),
        "L1",
        &p,
    );
    key(
        c,
        p.v(820),
        p.v(196),
        p.v(320),
        p.v(34),
        on(btn::TR),
        "R1",
        &p,
    );

    // D-pad
    let (dx, dy, k) = (p.v(230), p.v(400), p.v(46));
    let half = k / 2;
    key(c, dx - half, dy - half - k, k, k, pad.hat_y < 0, "^", &p);
    key(c, dx - half, dy + half, k, k, pad.hat_y > 0, "v", &p);
    key(c, dx - half - k, dy - half, k, k, pad.hat_x < 0, "<", &p);
    key(c, dx + half, dy - half, k, k, pad.hat_x > 0, ">", &p);

    // Sticks
    stick(
        c,
        p.v(470),
        p.v(400),
        p.v(90),
        pad.sticks[0],
        pad.sticks[1],
        on(btn::THUMBL),
        &p,
    );
    stick(
        c,
        p.v(810),
        p.v(400),
        p.v(90),
        pad.sticks[2],
        pad.sticks[3],
        on(btn::THUMBR),
        &p,
    );

    // Face buttons in Xbox positions
    let (fx, fy, r, o) = (p.v(1050), p.v(400), p.v(30), p.v(62));
    round_key(c, fx, fy + o, r, on(btn::SOUTH), "A", &p);
    round_key(c, fx + o, fy, r, on(btn::EAST), "B", &p);
    round_key(c, fx - o, fy, r, on(btn::X), "X", &p);
    round_key(c, fx, fy - o, r, on(btn::Y), "Y", &p);

    // View / Guide / Menu
    key(
        c,
        p.v(560),
        p.v(270),
        p.v(70),
        p.v(34),
        on(btn::SELECT),
        "VIEW",
        &p,
    );
    key(
        c,
        p.v(650),
        p.v(270),
        p.v(70),
        p.v(34),
        on(btn::START),
        "MENU",
        &p,
    );
    key(
        c,
        p.v(605),
        p.v(520),
        p.v(70),
        p.v(34),
        on(btn::MODE),
        "HOME",
        &p,
    );

    // Extra buttons: back paddles (+ QAM in clone mode)
    let labels: &[&str] = match st.mode {
        Mode::Clone => &["L4", "L5", "R4", "R5", "QAM"],
        Mode::Generic => &["P1", "P2", "P3", "P4"],
    };
    let x0 = c.w / 2 - (labels.len() as i32 * p.v(100) - p.v(20)) / 2;
    for (i, l) in labels.iter().enumerate() {
        let x = x0 + i as i32 * p.v(100);
        key(
            c,
            x,
            p.v(580),
            p.v(80),
            p.v(30),
            on(btn::EXTRA0 + i as u32),
            l,
            &p,
        );
    }

    // Trackpads (clone mode only)
    if let Some(x) = &st.extras {
        for (i, pad) in x.pads.iter().enumerate() {
            let cx = if i == 0 { p.v(230) } else { p.v(1050) };
            let (cy, half) = (p.v(560), p.v(56));
            let edge = if pad.touched {
                color::ACCENT
            } else {
                color::EDGE
            };
            c.rect(cx - half, cy - half, 2 * half, 2 * half, color::PANEL);
            c.frame(cx - half, cy - half, 2 * half, 2 * half, p.t(2), edge);
            if pad.touched {
                let r = (half - p.v(8)) as f32;
                let dx = (pad.x as f32 / 32767.0 * r) as i32;
                let dy = (pad.y as f32 / 32767.0 * r) as i32;
                c.circle(cx + dx, cy + dy, p.v(9), color::ACCENT);
            }
        }
    }

    // Exit hint with hold progress
    let sc = p.t(2);
    let hint = "Hold VIEW + MENU for 2 s to exit";
    let bw = Canvas::text_width(hint, sc);
    let hx = (c.w - bw) / 2;
    c.text(hx, p.v(650), hint, sc, color::TEXT);
    c.rect(hx, p.v(650) + 12 * sc, bw, p.t(6), color::KEY_OFF);
    c.rect(
        hx,
        p.v(650) + 12 * sc,
        (bw as f32 * st.exit_hold) as i32,
        p.t(6),
        color::WARN,
    );

    // Footer
    let max_chars = ((c.w - p.v(96)) / (8 * sc)).max(10) as usize;
    let src = st.source.as_deref().unwrap_or("looking for controller...");
    let mut line = format!("Input: {src}");
    if line.chars().count() > max_chars {
        line = line.chars().take(max_chars - 3).collect::<String>() + "...";
    }
    let fy = c.h - p.v(80);
    c.text(p.v(48), fy, &line, sc, color::DIM);
    c.text(
        p.v(48),
        fy + 12 * sc,
        &format!("USB: {}   Reports: {}", st.usb_state, st.reports),
        sc,
        color::DIM,
    );
}

// ---------------------------------------------------------------------------
// X11 window

/// Value for gamescope's STEAM_GAME window property, so Game Mode focuses
/// and shows our window. Normally Steam's overlay library sets it, but it
/// can't be preloaded into a static binary.
fn steam_game_id() -> Option<u32> {
    let app: u32 = std::env::var("SteamAppId").ok()?.parse().unwrap_or(0);
    if app != 0 {
        return Some(app);
    }
    let game: u64 = std::env::var("SteamGameId").ok()?.parse().ok()?;
    Some((game >> 32) as u32).filter(|v| *v != 0)
}

pub fn spawn(shared: Shared, quit: Arc<AtomicBool>) -> Option<thread::JoinHandle<()>> {
    if std::env::var_os("DISPLAY").is_none() {
        crate::log!("no DISPLAY; running without a status screen");
        return None;
    }
    Some(thread::spawn(move || {
        if let Err(e) = window_loop(shared, &quit) {
            crate::log!("status screen unavailable: {e}");
        }
    }))
}

fn window_loop(shared: Shared, quit: &AtomicBool) -> Result<(), Box<dyn std::error::Error>> {
    let (conn, screen_num) = x11rb::connect(None)?;
    let screen = conn.setup().roots[screen_num].clone();
    let (mut w, mut h) = (1280u16, 800u16);
    let win = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        win,
        screen.root,
        0,
        0,
        w,
        h,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .background_pixel(color::BG)
            .event_mask(EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY),
    )?;
    let atom = |name: &str| -> Result<u32, Box<dyn std::error::Error>> {
        Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
    };
    let wm_protocols = atom("WM_PROTOCOLS")?;
    let wm_delete = atom("WM_DELETE_WINDOW")?;
    let net_wm_name = atom("_NET_WM_NAME")?;
    let utf8 = atom("UTF8_STRING")?;
    let net_state = atom("_NET_WM_STATE")?;
    let fullscreen = atom("_NET_WM_STATE_FULLSCREEN")?;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"DeckJack",
    )?;
    conn.change_property8(PropMode::REPLACE, win, net_wm_name, utf8, b"DeckJack")?;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"deckjack\0DeckJack\0",
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        wm_protocols,
        AtomEnum::ATOM,
        &[wm_delete],
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        net_state,
        AtomEnum::ATOM,
        &[fullscreen],
    )?;
    if let Some(id) = steam_game_id() {
        let steam_game = atom("STEAM_GAME")?;
        conn.change_property32(
            PropMode::REPLACE,
            win,
            steam_game,
            AtomEnum::CARDINAL,
            &[id],
        )?;
    }
    let gc = conn.generate_id()?;
    conn.create_gc(gc, win, &CreateGCAux::new())?;
    conn.map_window(win)?;
    conn.flush()?;

    let depth = screen.root_depth;
    let max_req = conn.maximum_request_bytes();
    let mut canvas = Canvas::new(w as i32, h as i32);
    let mut last: Option<UiState> = None;

    while !quit.load(Ordering::Relaxed) {
        let mut dirty = false;
        while let Some(ev) = conn.poll_for_event()? {
            match ev {
                Event::Expose(_) => dirty = true,
                Event::ConfigureNotify(e) => {
                    if e.width != w || e.height != h {
                        (w, h) = (e.width, e.height);
                        dirty = true;
                    }
                }
                Event::ClientMessage(e) if e.data.as_data32()[0] == wm_delete => {
                    quit.store(true, Ordering::Relaxed);
                }
                _ => {}
            }
        }
        let snap = shared.lock().unwrap().clone();
        if dirty || last.as_ref() != Some(&snap) {
            canvas.resize(w as i32, h as i32);
            draw(&mut canvas, &snap);
            let row_bytes = w as usize * 4;
            let rows_per = ((max_req.saturating_sub(64)) / row_bytes).clamp(1, h as usize) as i32;
            let mut y = 0;
            while y < h as i32 {
                let n = rows_per.min(h as i32 - y);
                let data = canvas.bgrx_rows(y, n);
                conn.put_image(
                    ImageFormat::Z_PIXMAP,
                    win,
                    gc,
                    w,
                    n as u16,
                    0,
                    y as i16,
                    0,
                    depth,
                    &data,
                )?;
                y += n;
            }
            conn.flush()?;
            last = Some(snap);
        }
        thread::sleep(Duration::from_millis(16));
    }
    Ok(())
}
