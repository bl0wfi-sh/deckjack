//! `deckjack run`: what Steam launches. Sets the gadget up through the root
//! helper, forwards controller input to the PC, and tears down on exit.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::gadget::{self, Mode, UpOpts};
use crate::helper::{self, Problem, problem};
use crate::input::{self, Source};
use crate::report::{GamepadState, btn};
use crate::screen::{self, Link};
use crate::ui::{self, Phase, Shared, UiState};

pub struct RunOpts {
    pub headless: bool,
    pub device: Option<PathBuf>,
    pub mode: Mode,
    /// Second screen: the PC gets a monitor and a touchscreen too.
    pub screen: bool,
    pub usb3: bool,
    /// Show the start menu (no mode options on the command line).
    pub menu: bool,
}

impl RunOpts {
    pub fn up_opts(&self) -> UpOpts {
        UpOpts {
            screen: self.screen,
            usb3: self.usb3,
        }
    }
}

pub const EXIT_HOLD: Duration = Duration::from_secs(2);

/// Runs teardown however `run` exits (return, error, or panic unwind),
/// unless disarmed for an orderly shutdown.
struct Teardown(bool);
impl Drop for Teardown {
    fn drop(&mut self) {
        if self.0 {
            helper::down();
            crate::log!("teardown complete");
        }
    }
}

/// Orderly shutdown with a screen session: its threads may be blocked in
/// USB transfers that only the unbind releases.
pub fn stop_screen(session: Option<screen::Session>) {
    let Some(s) = session else {
        helper::down();
        return;
    };
    s.stop();
    let pending = helper::down_async();
    s.join();
    pending.wait();
}

fn find_source(device: &Option<PathBuf>) -> Option<Source> {
    let cand = match device {
        Some(p) => input::candidates()
            .0
            .into_iter()
            .find(|c| &c.path == p)
            .or_else(|| {
                crate::log!("{} is not a readable gamepad", p.display());
                None
            })?,
        None => input::candidates().0.into_iter().next()?,
    };
    match Source::open(cand.clone()) {
        Ok(s) => {
            crate::log!(
                "input: {} [{}] {}",
                cand.name,
                cand.kind(),
                cand.path.display()
            );
            Some(s)
        }
        Err(e) => {
            crate::log!("could not open {}: {e}", cand.path.display());
            None
        }
    }
}

pub fn set<F: FnOnce(&mut UiState)>(shared: &Shared, f: F) {
    f(&mut shared.lock().unwrap());
}

fn source_label(s: &Source) -> String {
    format!("{} ({})", s.info.name, s.info.kind())
}

/// Show a problem and wait until the user presses B (as reported by
/// `b_pressed`) or quits.
pub fn wait_on_problem(
    shared: &Shared,
    quit: &AtomicBool,
    mut b_pressed: impl FnMut() -> bool,
    p: Problem,
) {
    crate::log!("problem: {}: {}", p.title, p.body.replace('\n', " "));
    set(shared, |s| s.phase = Phase::Problem(p.title, p.body));
    let mut was_down = true; // ignore a B that is already held
    while !quit.load(Ordering::Relaxed) {
        let b = b_pressed();
        if b && !was_down {
            break;
        }
        was_down = b;
        sleep(Duration::from_millis(20));
    }
}

fn b_from(src: &mut Option<Source>) -> bool {
    let ok = src.as_mut().map(|s| s.pump().is_ok());
    match ok {
        Some(true) => src.as_ref().is_some_and(|s| s.state().pressed(btn::EAST)),
        Some(false) => {
            *src = None;
            false
        }
        None => false,
    }
}

pub fn run(opts: RunOpts) -> i32 {
    crate::logging::enable_file();
    crate::log!("deckjack {} starting", env!("CARGO_PKG_VERSION"));

    let quit = Arc::new(AtomicBool::new(false));
    for sig in [
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGHUP,
    ] {
        let _ = signal_hook::flag::register(sig, quit.clone());
    }
    let shared: Shared = Arc::new(Mutex::new(UiState::default()));
    let slot: ui::LinkSlot = Arc::new(Mutex::new(None));
    let ui_thread = if opts.headless {
        None
    } else {
        ui::spawn(shared.clone(), quit.clone(), slot.clone())
    };

    let mut opts = opts;
    let code = if !opts.menu {
        session(&opts, &shared, &quit, &slot)
    } else {
        // Menu -> session -> menu, until Quit or Steam closes us.
        let mut code = 0;
        while let Some(s) = crate::menu::run_menu(&shared, &quit) {
            (opts.mode, opts.screen, opts.usb3) = (s.mode, s.screen, s.usb3);
            code = session(&opts, &shared, &quit, &slot);
            if quit.load(Ordering::Relaxed) {
                break;
            }
        }
        code
    };

    quit.store(true, Ordering::Relaxed);
    if let Some(t) = ui_thread {
        let _ = t.join();
    }
    crate::log!("exit {code}");
    code
}

/// One run with fixed settings, until the exit combo, a problem the user
/// dismisses, or quit.
fn session(opts: &RunOpts, shared: &Shared, quit: &AtomicBool, slot: &ui::LinkSlot) -> i32 {
    crate::log!(
        "session: {:?}{}{}",
        opts.mode,
        if opts.screen { " + screen" } else { "" },
        if opts.usb3 { " (USB 3 allowed)" } else { "" }
    );
    let link = opts.screen.then(|| Link::new(opts.usb3));
    *slot.lock().unwrap() = link.clone();
    set(shared, |s| {
        *s = UiState {
            mode: opts.mode,
            from_menu: opts.menu,
            ..UiState::default()
        }
    });
    let code = match opts.mode {
        Mode::Generic => bridge(opts, shared, quit, link),
        Mode::Clone => crate::clone::bridge(shared, quit, opts.up_opts(), link),
    };
    *slot.lock().unwrap() = None;
    code
}

fn bridge(opts: &RunOpts, shared: &Shared, quit: &AtomicBool, link: Option<Arc<Link>>) -> i32 {
    // 1. Find the controller (Steam may still be creating its virtual pad).
    let mut src = None;
    let started = Instant::now();
    while src.is_none() && !quit.load(Ordering::Relaxed) {
        src = find_source(&opts.device);
        if src.is_none() {
            if started.elapsed() > Duration::from_secs(5) {
                let (_, errs) = input::candidates();
                let body = if errs.is_empty() {
                    "No gamepad input device was found. Launch DeckJack from Steam so Steam Input \
                     provides one, or run `deckjack doctor` in Desktop Mode."
                        .to_string()
                } else {
                    format!(
                        "Input devices exist but can't be read ({} denied). Run `deckjack doctor` in Desktop Mode.",
                        errs.len()
                    )
                };
                wait_on_problem(
                    shared,
                    quit,
                    || false,
                    problem("No controller found", &body),
                );
                return 2;
            }
            sleep(Duration::from_millis(250));
        }
    }
    let Some(src) = src else { return 0 };
    set(shared, |s| s.source = Some(source_label(&src)));

    // 2. Gadget up. With a second screen the FunctionFS functions need
    // their descriptors before the gadget can bind.
    let mut src = Some(src);
    let up = match helper::up(Mode::Generic, opts.up_opts()) {
        Ok(up) => up,
        Err(p) => {
            wait_on_problem(shared, quit, || b_from(&mut src), p);
            return 1;
        }
    };
    let mut teardown = Teardown(true);
    let prepared = match (&up.touch, &up.gud) {
        (Some(t), Some(g)) => match screen::prepare(t, g) {
            Ok(p) => Some(p),
            Err(p) => {
                wait_on_problem(shared, quit, || b_from(&mut src), p);
                return 1;
            }
        },
        _ => None,
    };
    let bound = match (up.hidg, up.udc) {
        (Some(h), Some(u)) => Ok((h, u)),
        _ => helper::bind().and_then(|b| match b.hidg {
            Some(h) => Ok((h, b.udc)),
            None => Err(problem(
                "USB setup failed",
                "bind reported no gamepad device",
            )),
        }),
    };
    let (hidg_path, udc) = match bound {
        Ok(v) => v,
        Err(p) => {
            wait_on_problem(shared, quit, || b_from(&mut src), p);
            return 1;
        }
    };
    let session = match (prepared, link) {
        (Some(p), Some(link)) => match screen::start(p, link) {
            Ok(s) => Some(s),
            Err(p) => {
                wait_on_problem(shared, quit, || b_from(&mut src), p);
                return 1;
            }
        },
        _ => None,
    };
    crate::log!("gadget up: {} on {udc}", hidg_path.display());
    let mut hidg = match OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&hidg_path)
    {
        Ok(f) => f,
        Err(e) => {
            wait_on_problem(
                shared,
                quit,
                || b_from(&mut src),
                problem("Can't open gadget", &e.to_string()),
            );
            return 1;
        }
    };

    // 3. Forward.
    forward(&mut src, &mut hidg, &udc, opts, shared, quit);

    // 4. Leave the PC with a neutral controller before unplugging it.
    set(shared, |s| s.phase = Phase::Stopping);
    let neutral = GamepadState::default().encode();
    for _ in 0..20 {
        match hidg.write(&neutral) {
            Ok(n) if n == neutral.len() => break,
            _ => sleep(Duration::from_millis(5)),
        }
    }
    sleep(Duration::from_millis(30));
    drop(hidg);
    teardown.0 = false;
    stop_screen(session);
    crate::log!("teardown complete");
    0
}

fn forward(
    src: &mut Option<Source>,
    hidg: &mut File,
    udc: &str,
    opts: &RunOpts,
    shared: &Shared,
    quit: &AtomicBool,
) {
    let mut state = src.as_ref().map(|s| s.state()).unwrap_or_default();
    let mut sent: Option<GamepadState> = None;
    let mut reports: u64 = 0;
    let mut backoff_until = Instant::now();
    let mut hold_start: Option<Instant> = None;
    let mut usb_state = String::new();
    let mut next_usb_check = Instant::now();
    let mut next_reopen = Instant::now();
    let mut ui_dirty = true;
    let mut next_ui = Instant::now();

    while !quit.load(Ordering::Relaxed) {
        let now = Instant::now();
        let pending = sent != Some(state);
        let want_write = pending && now >= backoff_until;

        let mut fds = Vec::with_capacity(2);
        if let Some(s) = src.as_ref() {
            fds.push(libc::pollfd {
                fd: s.fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let hidg_idx = fds.len();
        if want_write {
            fds.push(libc::pollfd {
                fd: hidg.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            });
        }
        let timeout = if pending && !want_write { 10 } else { 50 };
        // SAFETY: fds is a valid, correctly sized array of pollfd.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            crate::log!("poll failed: {}", io::Error::last_os_error());
            sleep(Duration::from_millis(10));
        }

        // Input.
        if let Some(s) = src.as_mut()
            && fds[0].revents != 0
        {
            match s.pump() {
                Ok(true) => {
                    let new = s.state();
                    if new != state {
                        state = new;
                        ui_dirty = true;
                    }
                }
                Ok(false) => {}
                Err(e) => {
                    crate::log!("input device lost: {e}");
                    *src = None;
                    state = GamepadState::default();
                    ui_dirty = true;
                    set(shared, |u| u.source = None);
                }
            }
        }
        if src.is_none() && now >= next_reopen {
            next_reopen = now + Duration::from_secs(1);
            if let Some(s) = find_source(&opts.device) {
                state = s.state();
                set(shared, |u| u.source = Some(source_label(&s)));
                *src = Some(s);
            }
        }

        // Output.
        if want_write
            && fds
                .get(hidg_idx)
                .is_some_and(|f| f.revents & libc::POLLOUT != 0)
        {
            match hidg.write(&state.encode()) {
                Ok(n) if n == crate::report::REPORT_LEN => {
                    sent = Some(state);
                    reports += 1;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                _ => backoff_until = now + Duration::from_millis(100), // host not ready
            }
        }

        // USB connection state.
        if now >= next_usb_check {
            next_usb_check = now + Duration::from_millis(250);
            let st = gadget::udc_state(udc).unwrap_or_else(|| "unknown".into());
            if st != usb_state {
                crate::log!("usb: {st}");
                if st == "configured" {
                    sent = None; // host just (re)enumerated us: resend
                    backoff_until = now;
                }
                usb_state = st;
                ui_dirty = true;
            }
        }

        // Exit combo: hold View + Menu.
        let combo = state.pressed(btn::SELECT) && state.pressed(btn::START);
        let hold = match (combo, hold_start) {
            (true, None) => {
                hold_start = Some(now);
                0.0
            }
            (true, Some(t)) => (now - t).as_secs_f32() / EXIT_HOLD.as_secs_f32(),
            (false, _) => {
                hold_start = None;
                0.0
            }
        };
        if hold >= 1.0 {
            crate::log!("exit combo held");
            break;
        }

        if ui_dirty || hold > 0.0 || now >= next_ui {
            ui_dirty = false;
            next_ui = now + Duration::from_millis(100);
            set(shared, |u| {
                u.pad = state;
                u.exit_hold = hold.min(1.0);
                u.reports = reports;
                u.usb_state = usb_state.clone();
                u.phase = if usb_state == "configured" {
                    Phase::Connected
                } else {
                    Phase::WaitingForPc
                };
            });
        }
    }
}
