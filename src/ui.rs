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
use crate::gud;
use crate::menu::{self, MenuView};
use crate::report::{GamepadState, btn};
use crate::screen::Link;
use crate::touch::Touch;

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// The start menu.
    Menu,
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
    /// Second screen status, when enabled and not showing the PC's picture.
    pub screen: Option<String>,
    /// Shown while phase is Menu.
    pub menu: Option<MenuView>,
    /// Started from the menu: B on a problem goes back to it.
    pub from_menu: bool,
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
            screen: None,
            menu: None,
            from_menu: false,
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
        match (&st.phase, st.mode) {
            (Phase::Menu, _) => "Your Steam Deck as a USB controller",
            (_, Mode::Clone) => "Steam Deck controller over USB",
            (_, Mode::Generic) => "Steam Deck -> generic USB gamepad",
        },
        p.t(2),
        color::DIM,
    );
    let (label, col) = match &st.phase {
        Phase::Menu => ("READY", color::ACCENT),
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

    if let (Phase::Menu, Some(m)) = (&st.phase, &st.menu) {
        draw_menu(c, m, &p);
        return;
    }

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
            if st.from_menu {
                "Press B to go back"
            } else {
                "Press B to exit"
            },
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
    let hint = if st.from_menu {
        "Hold VIEW + MENU for 2 s for the menu"
    } else {
        "Hold VIEW + MENU for 2 s to exit"
    };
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
    if let Some(s) = &st.screen {
        c.text(p.v(48), fy - 12 * sc, s, sc, color::ACCENT);
    }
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
// Start menu

/// Rectangle of a menu item in a `w` x `h` window: (x, y, width, height).
fn menu_rect(item: usize, w: i32, h: i32) -> (i32, i32, i32, i32) {
    let p = Px {
        s: (w as f32 / 1280.0).min(h as f32 / 800.0),
    };
    let (x0, x1) = (p.v(140), w - p.v(140));
    match item {
        menu::START => (x0, p.v(470), (x1 - x0) / 2 - p.v(20), p.v(76)),
        menu::QUIT => {
            let half = (x1 - x0) / 2 + p.v(20);
            (x0 + half, p.v(470), x1 - x0 - half, p.v(76))
        }
        row => (x0, p.v(160) + row as i32 * p.v(92), x1 - x0, p.v(76)),
    }
}

fn menu_hit(w: i32, h: i32, x: i32, y: i32) -> Option<usize> {
    (0..=menu::QUIT).find(|&i| {
        let (rx, ry, rw, rh) = menu_rect(i, w, h);
        x >= rx && x < rx + rw && y >= ry && y < ry + rh
    })
}

fn draw_menu(c: &mut Canvas, m: &MenuView, p: &Px) {
    let (w, h) = (c.w, c.h);
    for item in 0..menu::OPTION_ROWS {
        let (x, y, rw, rh) = menu_rect(item, w, h);
        let sel = m.selected == item;
        c.rect(x, y, rw, rh, if sel { color::PANEL } else { color::BG });
        c.frame(
            x,
            y,
            rw,
            rh,
            p.t(2),
            if sel { color::ACCENT } else { color::EDGE },
        );
        let sc = p.t(3);
        let ty = y + (rh - 8 * sc) / 2;
        c.text(x + p.v(28), ty, menu::label(item), sc, color::DIM);
        let v = menu::value(item, &m.settings);
        let shown = if sel {
            format!("< {v} >")
        } else {
            v.to_string()
        };
        let vw = Canvas::text_width(&shown, sc);
        let col = if sel { color::TEXT } else { color::DIM };
        c.text(x + rw - p.v(28) - vw, ty, &shown, sc, col);
    }
    for item in [menu::START, menu::QUIT] {
        let (x, y, rw, rh) = menu_rect(item, w, h);
        let sel = m.selected == item;
        let (bg, fg) = match (sel, item) {
            (true, menu::START) => (color::GOOD, color::BG),
            (true, _) => (color::BAD, color::BG),
            (false, _) => (color::PANEL, color::DIM),
        };
        c.rect(x, y, rw, rh, bg);
        let sc = p.t(4);
        c.text_centered(x + rw / 2, y + (rh - 8 * sc) / 2, menu::label(item), sc, fg);
    }
    // Help for the selected item.
    let sc = p.t(2);
    let (x0, _, tw, _) = menu_rect(menu::CONTROLLER, w, h);
    let max_chars = (tw / (8 * sc)).max(10) as usize;
    for (i, line) in wrap(menu::help(m.selected, &m.settings), max_chars)
        .iter()
        .enumerate()
    {
        c.text(x0, p.v(590) + i as i32 * 14 * sc, line, sc, color::TEXT);
    }
    c.text_centered(
        w / 2,
        h - p.v(60),
        "D-pad: move   Left/Right: change   A: select   B: quit",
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

/// The current session's second-screen link, if any. Changes between
/// sessions when the user picks different settings in the menu.
pub type LinkSlot = Arc<Mutex<Option<Arc<Link>>>>;

/// Taps on menu items, from the window to the menu loop.
static MENU_TAPS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

pub fn take_menu_taps() -> Vec<usize> {
    std::mem::take(&mut *MENU_TAPS.lock().unwrap())
}

pub fn spawn(
    shared: Shared,
    quit: Arc<AtomicBool>,
    link: LinkSlot,
) -> Option<thread::JoinHandle<()>> {
    if std::env::var_os("DISPLAY").is_none() {
        crate::log!("no DISPLAY; running without a status screen");
        return None;
    }
    Some(thread::spawn(move || {
        if let Err(e) = window_loop(shared, &quit, &link) {
            crate::log!("status screen unavailable: {e}");
        }
    }))
}

fn window_loop(
    shared: Shared,
    quit: &AtomicBool,
    slot: &LinkSlot,
) -> Result<(), Box<dyn std::error::Error>> {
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
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::BUTTON_MOTION,
            ),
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
    // Showing the PC's picture (second screen) rather than the status.
    let mut presenting = false;
    let mut finger_down = false;
    let put = |data: &[u8], width: u16, rows: u16, x: i16, y: i16| {
        conn.put_image(
            ImageFormat::Z_PIXMAP,
            win,
            gc,
            width,
            rows,
            x,
            y,
            0,
            depth,
            data,
        )
        .map(|_| ())
    };

    while !quit.load(Ordering::Relaxed) {
        let current = slot.lock().unwrap().clone();
        let link = current.as_deref();
        let mut dirty = false;
        while let Some(ev) = conn.poll_for_event()? {
            let touch = match ev {
                Event::Expose(_) => {
                    dirty = true;
                    None
                }
                Event::ConfigureNotify(e) => {
                    if e.width != w || e.height != h {
                        (w, h) = (e.width, e.height);
                        dirty = true;
                    }
                    None
                }
                Event::ClientMessage(e) if e.data.as_data32()[0] == wm_delete => {
                    quit.store(true, Ordering::Relaxed);
                    None
                }
                // Game Mode delivers touches on our window as button 1.
                Event::ButtonPress(e) if e.detail == 1 => Some((true, e.event_x, e.event_y)),
                Event::MotionNotify(e) if finger_down => Some((true, e.event_x, e.event_y)),
                Event::ButtonRelease(e) if e.detail == 1 => Some((false, e.event_x, e.event_y)),
                _ => None,
            };
            // A tap on the start menu.
            let menu_shown = last.as_ref().is_some_and(|s| s.phase == Phase::Menu);
            if let Some((true, x, y)) = touch
                && menu_shown
                && !finger_down
                && let Some(item) = menu_hit(w as i32, h as i32, x as i32, y as i32)
            {
                MENU_TAPS.lock().unwrap().push(item);
            }
            if let (Some((down, x, y)), Some(link)) = (touch, link) {
                if presenting || finger_down {
                    let (fw, fh) = (gud::WIDTH as i32, gud::HEIGHT as i32);
                    let v = view(w as i32, h as i32, fw, fh);
                    let fx = (x as i32 - v.x) * fw / v.w.max(1);
                    let fy = (y as i32 - v.y) * fh / v.h.max(1);
                    link.push_touch(Touch::at(down, fx, fy, fw, fh));
                }
                finger_down = down && (presenting || finger_down);
            }
        }
        let mut snap = shared.lock().unwrap().clone();
        let show = link.is_some_and(|l| {
            l.showing() && snap.phase == Phase::Connected && snap.exit_hold == 0.0
        });
        if let Some(l) = link
            && !show
        {
            snap.screen = Some(l.status_line());
        }

        if show {
            let link = link.unwrap();
            if !presenting || dirty {
                // Clear the margins, then draw the whole picture.
                canvas.resize(w as i32, h as i32);
                canvas.clear(0);
                send_canvas(&canvas, w, h, max_req, &put)?;
                link.frame.lock().unwrap().damage =
                    Some((0, 0, gud::WIDTH as usize, gud::HEIGHT as usize));
                presenting = true;
            }
            let (img, frame_seq) = take_damage(link, w as i32, h as i32);
            if let Some((data, x, y, iw, ih)) = img {
                let rows_per =
                    ((max_req.saturating_sub(64)) / (iw as usize * 4)).clamp(1, ih as usize);
                for (i, chunk) in data.chunks(rows_per * iw as usize * 4).enumerate() {
                    let rows = (chunk.len() / (iw as usize * 4)) as u16;
                    put(chunk, iw, rows, x, y + (i * rows_per) as i16)?;
                }
            }
            conn.flush()?;
            link.wait_frame(frame_seq, Duration::from_millis(16));
            continue;
        }
        if presenting {
            presenting = false;
            dirty = true;
        }
        if dirty || last.as_ref() != Some(&snap) {
            canvas.resize(w as i32, h as i32);
            draw(&mut canvas, &snap);
            send_canvas(&canvas, w, h, max_req, &put)?;
            conn.flush()?;
            last = Some(snap);
        }
        thread::sleep(Duration::from_millis(16));
    }
    Ok(())
}

type Put<'a> = dyn Fn(&[u8], u16, u16, i16, i16) -> Result<(), x11rb::errors::ConnectionError> + 'a;

fn send_canvas(
    canvas: &Canvas,
    w: u16,
    h: u16,
    max_req: usize,
    put: &Put,
) -> Result<(), x11rb::errors::ConnectionError> {
    let row_bytes = w as usize * 4;
    let rows_per = ((max_req.saturating_sub(64)) / row_bytes).clamp(1, h as usize) as i32;
    let mut y = 0;
    while y < h as i32 {
        let n = rows_per.min(h as i32 - y);
        put(&canvas.bgrx_rows(y, n), w, n as u16, 0, y as i16)?;
        y += n;
    }
    Ok(())
}

/// Where the PC's picture goes in a `w` x `h` window: centred, scaled down
/// to fit if the window is smaller, never scaled up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct View {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

fn view(w: i32, h: i32, fw: i32, fh: i32) -> View {
    let (vw, vh) = if w >= fw && h >= fh {
        (fw, fh)
    } else if w * fh <= h * fw {
        (w, (w * fh / fw).max(1))
    } else {
        ((h * fw / fh).max(1), h)
    };
    View {
        x: (w - vw) / 2,
        y: (h - vh) / 2,
        w: vw,
        h: vh,
    }
}

type Image = (Vec<u8>, i16, i16, u16, u16);

/// Take the changed part of the PC's picture as BGRX rows for the window.
fn take_damage(link: &Link, w: i32, h: i32) -> (Option<Image>, u64) {
    let mut f = link.frame.lock().unwrap();
    let seq = f.seq;
    let Some((x0, y0, x1, y1)) = f.damage.take() else {
        return (None, seq);
    };
    let v = view(w, h, f.w as i32, f.h as i32);
    if v.w == f.w as i32 && v.h == f.h as i32 {
        let (iw, ih) = (x1 - x0, y1 - y0);
        let mut data = Vec::with_capacity(iw * ih * 4);
        for row in y0..y1 {
            for p in &f.px[row * f.w + x0..row * f.w + x1] {
                data.extend_from_slice(&p.to_le_bytes());
            }
        }
        let img = (
            data,
            (v.x + x0 as i32) as i16,
            (v.y + y0 as i32) as i16,
            iw as u16,
            ih as u16,
        );
        return (Some(img), seq);
    }
    // Smaller window: nearest-neighbour scale of the whole picture.
    let mut data = Vec::with_capacity((v.w * v.h * 4) as usize);
    for dy in 0..v.h {
        let sy = (dy as usize * f.h) / v.h as usize;
        for dx in 0..v.w {
            let sx = (dx as usize * f.w) / v.w as usize;
            data.extend_from_slice(&f.px[sy * f.w + sx].to_le_bytes());
        }
    }
    (
        Some((data, v.x as i16, v.y as i16, v.w as u16, v.h as u16)),
        seq,
    )
}

#[cfg(test)]
mod view_tests {
    use super::*;

    #[test]
    fn fits_and_centres() {
        assert_eq!(
            view(1280, 800, 1280, 800),
            View {
                x: 0,
                y: 0,
                w: 1280,
                h: 800
            }
        );
        assert_eq!(
            view(1920, 1080, 1280, 800),
            View {
                x: 320,
                y: 140,
                w: 1280,
                h: 800
            }
        );
        assert_eq!(
            view(640, 480, 1280, 800),
            View {
                x: 0,
                y: 40,
                w: 640,
                h: 400
            }
        );
    }
}

/// Needs an X server: `Xvfb :99 -screen 0 1280x800x24 &` then
/// `DECKJACK_TEST_DISPLAY=:99 cargo test -- --ignored window`.
#[cfg(test)]
mod window_tests {
    use super::*;
    use crate::screen::Link;
    use x11rb::protocol::xproto::{ButtonPressEvent, ImageFormat};

    fn find_window(conn: &impl Connection, root: u32) -> Option<u32> {
        let tree = conn.query_tree(root).ok()?.reply().ok()?;
        tree.children.into_iter().find(|w| {
            conn.get_property(false, *w, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 16)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|p| p.value == b"DeckJack")
        })
    }

    #[test]
    #[ignore]
    fn window_shows_picture_and_sends_touches() {
        let Ok(display) = std::env::var("DECKJACK_TEST_DISPLAY") else {
            return;
        };
        // SAFETY: single-threaded at this point; only this test reads DISPLAY.
        unsafe { std::env::set_var("DISPLAY", &display) };
        let link = Link::new(false);
        {
            let mut f = link.frame.lock().unwrap();
            let w = f.w;
            for y in 0..f.h {
                for x in 0..w {
                    f.px[y * w + x] = if x < 640 { 0xff0000 } else { 0x0000ff };
                }
            }
            f.damage = Some((0, 0, w, f.h));
            f.seq = 1;
        }
        link.touch_enabled.store(true, Ordering::Relaxed);
        link.display_on.store(true, Ordering::Relaxed);
        link.has_frame.store(true, Ordering::Relaxed);
        let shared: Shared = Arc::new(Mutex::new(UiState {
            phase: Phase::Connected,
            ..UiState::default()
        }));
        let quit = Arc::new(AtomicBool::new(false));
        let slot: LinkSlot = Arc::new(Mutex::new(Some(link.clone())));
        let t = spawn(shared.clone(), quit.clone(), slot.clone()).unwrap();
        thread::sleep(Duration::from_millis(800));

        let (conn, n) = x11rb::connect(Some(&display)).unwrap();
        let root = conn.setup().roots[n].root;
        let win = find_window(&conn, root).expect("DeckJack window");
        let img = conn
            .get_image(ImageFormat::Z_PIXMAP, win, 0, 0, 1280, 800, !0)
            .unwrap()
            .reply()
            .unwrap();
        let px = |x: usize, y: usize| {
            let i = (y * 1280 + x) * 4;
            u32::from_le_bytes([img.data[i], img.data[i + 1], img.data[i + 2], 0])
        };
        assert_eq!(px(10, 10), 0xff0000);
        assert_eq!(px(1270, 790), 0x0000ff);

        // A finger at (320, 200), dragged to (960, 600), lifted.
        let send = |kind: u8, x: i16, y: i16| {
            let ev = ButtonPressEvent {
                response_type: kind,
                detail: if kind == 6 { 0 } else { 1 },
                sequence: 0,
                time: 0,
                root,
                event: win,
                child: 0,
                root_x: x,
                root_y: y,
                event_x: x,
                event_y: y,
                state: if kind == 6 {
                    0x100u16.into()
                } else {
                    0u16.into()
                },
                same_screen: true,
            };
            let mask = match kind {
                4 => EventMask::BUTTON_PRESS,
                5 => EventMask::BUTTON_RELEASE,
                _ => EventMask::BUTTON_MOTION,
            };
            conn.send_event(false, win, mask, ev).unwrap();
            conn.flush().unwrap();
            thread::sleep(Duration::from_millis(60));
        };
        send(4, 320, 200); // ButtonPress
        send(6, 960, 600); // MotionNotify
        send(5, 960, 600); // ButtonRelease
        thread::sleep(Duration::from_millis(100));
        let got: Vec<_> = std::iter::from_fn(|| link.pop_touch()).collect();
        let want = [
            Touch::at(true, 320, 200, 1280, 800),
            Touch::at(true, 960, 600, 1280, 800),
            Touch::at(false, 960, 600, 1280, 800),
        ];
        assert_eq!(got, want);

        // Back at the menu (no screen link): taps pick menu items.
        *slot.lock().unwrap() = None;
        crate::run::set(&shared, |s| {
            s.phase = Phase::Menu;
            s.menu = Some(MenuView::new(menu::Settings::default()));
        });
        thread::sleep(Duration::from_millis(400));
        let _ = take_menu_taps();
        for (x, y) in [(380, 508), (900, 508), (640, 290), (640, 700)] {
            send(4, x, y);
            send(5, x, y);
        }
        thread::sleep(Duration::from_millis(100));
        assert_eq!(take_menu_taps(), [menu::START, menu::QUIT, menu::SCREEN]);
        quit.store(true, Ordering::Relaxed);
        t.join().unwrap();
    }
}
