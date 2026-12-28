//! The start menu: one Steam entry, and the choice of controller mode,
//! second screen and USB speed on the Deck itself. Choices are remembered;
//! Start is preselected so a single A press starts with the last settings.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::Duration;

use crate::deck::{self, REPORT_LEN};
use crate::gadget::Mode;
use crate::input::{self, Source};
use crate::report::{GamepadState, btn};
use crate::run::set;
use crate::ui::{self, Phase, Shared};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub mode: Mode,
    pub screen: bool,
    pub usb3: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            mode: Mode::Clone,
            screen: false,
            usb3: false,
        }
    }
}

fn settings_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".config/deckjack/settings"))
}

fn parse(text: &str) -> Settings {
    let mut s = Settings::default();
    for line in text.lines() {
        match line.trim().split_once('=') {
            Some(("mode", v)) => s.mode = Mode::parse(v.trim()).unwrap_or(s.mode),
            Some(("screen", v)) => s.screen = v.trim() == "on",
            Some(("usb", v)) => s.usb3 = v.trim() == "3",
            _ => {}
        }
    }
    s
}

fn format(s: &Settings) -> String {
    format!(
        "mode={}\nscreen={}\nusb={}\n",
        if s.mode == Mode::Clone {
            "clone"
        } else {
            "generic"
        },
        if s.screen { "on" } else { "off" },
        if s.usb3 { "3" } else { "2" },
    )
}

pub fn load() -> Settings {
    settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| parse(&t))
        .unwrap_or_default()
}

pub fn save(s: &Settings) {
    let Some(p) = settings_path() else { return };
    let r = p
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|_| std::fs::write(&p, format(s)));
    if let Err(e) = r {
        crate::log!("saving settings: {e}");
    }
}

// ---------------------------------------------------------------------------
// Menu state (pure, unit-tested)

/// Items, top to bottom; Start and Quit share the last line.
pub const CONTROLLER: usize = 0;
pub const SCREEN: usize = 1;
pub const USB: usize = 2;
pub const START: usize = 3;
pub const QUIT: usize = 4;
pub const OPTION_ROWS: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuView {
    pub selected: usize,
    pub settings: Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    Up,
    Down,
    Left,
    Right,
    Accept,
    Back,
    /// A tap on an item in the window.
    Tap(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Start,
    Quit,
}

pub fn label(item: usize) -> &'static str {
    match item {
        CONTROLLER => "Controller",
        SCREEN => "Second screen",
        USB => "USB speed",
        START => "Start",
        _ => "Quit",
    }
}

pub fn value(item: usize, s: &Settings) -> &'static str {
    match item {
        CONTROLLER if s.mode == Mode::Clone => "Steam Deck (clone)",
        CONTROLLER => "Generic gamepad",
        SCREEN if s.screen => "On",
        SCREEN => "Off",
        USB if s.usb3 => "USB 3",
        USB => "USB 2",
        _ => "",
    }
}

pub fn help(item: usize, s: &Settings) -> &'static str {
    match item {
        CONTROLLER if s.mode == Mode::Clone => {
            "The PC sees the Deck's own controller. Best with Steam on the PC: \
             trackpads, gyro, back buttons and rumble."
        }
        CONTROLLER => {
            "The PC sees a plain gamepad that follows your Steam Input layout on the \
             Deck. For PCs without Steam, or games that want an ordinary controller."
        }
        SCREEN if s.screen => {
            "The PC also gets a \"DeckJack\" monitor and a touchscreen. Linux PCs. In \
             clone mode, run `sudo ./deckjack pc-setup` on the PC once."
        }
        SCREEN => {
            "Turn on to use the Deck's screen as a second monitor with touch: an \
             emulator's bottom screen, sim instruments, chat or maps."
        }
        USB if s.usb3 => {
            "Faster screen updates. Needs a good USB 3 data cable; if the PC keeps \
             disconnecting, switch back to USB 2."
        }
        USB => {
            "Works with most cables. Plenty for the controller; the second screen \
             manages about 15-25 full-screen updates a second."
        }
        START => "Start with these settings. Hold VIEW + MENU for 2 s to come back here.",
        _ => "Close DeckJack.",
    }
}

impl MenuView {
    pub fn new(settings: Settings) -> MenuView {
        MenuView {
            selected: START,
            settings,
        }
    }

    fn toggle(&mut self, item: usize) {
        let s = &mut self.settings;
        match item {
            CONTROLLER => {
                s.mode = if s.mode == Mode::Clone {
                    Mode::Generic
                } else {
                    Mode::Clone
                }
            }
            SCREEN => s.screen = !s.screen,
            USB => s.usb3 = !s.usb3,
            _ => {}
        }
    }

    pub fn handle(&mut self, i: Input) -> Option<Outcome> {
        let sel = self.selected;
        match i {
            Input::Up if sel >= START => self.selected = OPTION_ROWS - 1,
            Input::Up => self.selected = sel.saturating_sub(1),
            Input::Down if sel + 1 < OPTION_ROWS => self.selected = sel + 1,
            Input::Down if sel < START => self.selected = START,
            Input::Down => {}
            Input::Left | Input::Right if sel >= START => {
                self.selected = if sel == START { QUIT } else { START }
            }
            Input::Left | Input::Right => self.toggle(sel),
            Input::Accept if sel == START => return Some(Outcome::Start),
            Input::Accept if sel == QUIT => return Some(Outcome::Quit),
            Input::Accept => self.toggle(sel),
            Input::Back => return Some(Outcome::Quit),
            Input::Tap(item) => {
                self.selected = item;
                match item {
                    START => return Some(Outcome::Start),
                    QUIT => return Some(Outcome::Quit),
                    _ => self.toggle(item),
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Input: the Deck's built-in controller (raw), else any gamepad

enum Pad {
    Raw(File),
    Evdev(Box<Source>),
}

impl Pad {
    fn open() -> Option<Pad> {
        if let Some(path) = deck::find().and_then(|d| {
            d.interfaces
                .into_iter()
                .find(|i| i.number == deck::CONTROLLER_INTERFACE)
                .and_then(|i| i.hidraw)
        }) {
            match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
            {
                Ok(f) => return Some(Pad::Raw(f)),
                Err(e) => crate::log!("menu input {}: {e}", path.display()),
            }
        }
        let c = input::candidates().0.into_iter().next()?;
        Source::open(c).ok().map(|s| Pad::Evdev(Box::new(s)))
    }

    /// Latest state, or None if nothing new arrived.
    fn poll(&mut self) -> io::Result<Option<GamepadState>> {
        match self {
            Pad::Raw(f) => {
                let mut buf = [0u8; REPORT_LEN];
                let mut newest = None;
                loop {
                    match f.read(&mut buf) {
                        Ok(REPORT_LEN) => newest = deck::decode(&buf).map(|(s, _)| s),
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(newest),
                        Err(e) => return Err(e),
                    }
                }
            }
            Pad::Evdev(s) => Ok(s.pump()?.then(|| s.state())),
        }
    }
}

/// Buttons and directions as a bitmask, so presses are edges.
fn held(s: &GamepadState) -> u32 {
    const DEAD: i16 = 20000;
    let mut m = 0;
    let (x, y) = (s.sticks[0], s.sticks[1]);
    if s.hat_y < 0 || y < -DEAD {
        m |= 1;
    }
    if s.hat_y > 0 || y > DEAD {
        m |= 2;
    }
    if s.hat_x < 0 || x < -DEAD {
        m |= 4;
    }
    if s.hat_x > 0 || x > DEAD {
        m |= 8;
    }
    if s.pressed(btn::SOUTH) {
        m |= 16;
    }
    if s.pressed(btn::EAST) {
        m |= 32;
    }
    m
}

fn inputs(pressed: u32) -> impl Iterator<Item = Input> {
    [
        (1, Input::Up),
        (2, Input::Down),
        (4, Input::Left),
        (8, Input::Right),
        (16, Input::Accept),
        (32, Input::Back),
    ]
    .into_iter()
    .filter(move |(bit, _)| pressed & bit != 0)
    .map(|(_, i)| i)
}

/// Show the menu until Start (returns the chosen settings) or Quit/exit.
pub fn run_menu(shared: &Shared, quit: &AtomicBool) -> Option<Settings> {
    let mut view = MenuView::new(load());
    set(shared, |s| {
        *s = ui::UiState {
            phase: Phase::Menu,
            mode: view.settings.mode,
            menu: Some(view.clone()),
            ..Default::default()
        }
    });
    ui::take_menu_taps();
    let mut pad = Pad::open();
    if pad.is_none() {
        crate::log!("menu: no controller found; touch still works");
    }
    // Buttons still held from before (A that launched us, the exit combo)
    // only count once released.
    let mut prev = u32::MAX;
    while !quit.load(Ordering::Relaxed) {
        let mut events: Vec<Input> = ui::take_menu_taps().into_iter().map(Input::Tap).collect();
        match pad.as_mut().map(|p| p.poll()) {
            Some(Ok(Some(s))) => {
                let now = held(&s);
                events.extend(inputs(now & !prev));
                prev = now;
            }
            Some(Ok(None)) => {}
            Some(Err(e)) => {
                crate::log!("menu input: {e}");
                pad = None;
            }
            None => prev = 0,
        }
        for i in events {
            let outcome = view.handle(i);
            set(shared, |s| {
                s.menu = Some(view.clone());
                s.mode = view.settings.mode;
            });
            match outcome {
                Some(Outcome::Start) => {
                    save(&view.settings);
                    crate::log!("menu: start {:?}", view.settings);
                    return Some(view.settings);
                }
                Some(Outcome::Quit) => return None,
                None => {}
            }
        }
        sleep(Duration::from_millis(16));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip() {
        let s = Settings {
            mode: Mode::Generic,
            screen: true,
            usb3: true,
        };
        assert_eq!(parse(&format(&s)), s);
        assert_eq!(parse("garbage\nmode=nope"), Settings::default());
    }

    #[test]
    fn start_is_preselected_and_navigation() {
        let mut m = MenuView::new(Settings::default());
        assert_eq!(m.selected, START);
        assert_eq!(m.handle(Input::Down), None);
        assert_eq!(m.selected, START);
        m.handle(Input::Right);
        assert_eq!(m.selected, QUIT);
        m.handle(Input::Up);
        assert_eq!(m.selected, USB);
        m.handle(Input::Right);
        assert!(m.settings.usb3);
        m.handle(Input::Up);
        m.handle(Input::Accept);
        assert!(m.settings.screen);
        m.handle(Input::Up);
        m.handle(Input::Up); // stays at the top
        assert_eq!(m.selected, CONTROLLER);
        m.handle(Input::Left);
        assert_eq!(m.settings.mode, Mode::Generic);
        m.handle(Input::Down);
        m.handle(Input::Down);
        m.handle(Input::Down);
        assert_eq!(m.selected, START);
        assert_eq!(m.handle(Input::Accept), Some(Outcome::Start));
        assert_eq!(m.handle(Input::Back), Some(Outcome::Quit));
        assert_eq!(m.handle(Input::Tap(SCREEN)), None);
        assert!(!m.settings.screen);
        assert_eq!(m.handle(Input::Tap(QUIT)), Some(Outcome::Quit));
    }

    #[test]
    fn presses_are_edges() {
        let mut s = GamepadState {
            hat_y: -1,
            ..Default::default()
        };
        s.set_button(btn::SOUTH, true);
        let now = held(&s);
        let edges = |prev: u32| inputs(now & !prev).collect::<Vec<_>>();
        let idle = held(&GamepadState::default());
        assert_eq!(edges(idle), [Input::Up, Input::Accept]);
        assert_eq!(edges(now), []); // still held: nothing new
        assert_eq!(edges(u32::MAX), []); // held before the menu opened
    }
}
