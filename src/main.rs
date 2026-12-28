//! deckjack: use a Steam Deck as a USB controller for another computer.

mod canvas;
mod clone;
mod deck;
mod ffs;
mod gadget;
mod gud;
mod helper;
mod input;
mod install;
mod logging;
mod menu;
mod pcsetup;
mod report;
mod run;
mod screen;
mod service;
mod steam;
mod touch;
mod ui;
mod vdf;

use std::path::PathBuf;
use std::process::exit;

const USAGE: &str = "\
deckjack - use your Steam Deck as a USB controller for another computer

USAGE:
    deckjack install [--no-steam]   Install (Desktop Mode, asks for sudo once)
    deckjack uninstall              Remove everything install added
    deckjack run [OPTIONS]          Start (what the Steam entry runs). With no
                                    options, shows the menu; with any, starts
                                    right away
    deckjack doctor                 Check BIOS mode, install and input devices
    deckjack preview <out.png>      Render the status screen to a PNG
    deckjack pc-setup [--remove]    On a Linux PC, as root: let its display driver
                                    use the Deck's screen in clone mode
    deckjack version

RUN OPTIONS:
    --headless          Don't open the status screen
    --mode clone        (default) PC sees the Deck's own controller: trackpads,
                        gyro, back buttons, haptics, full Steam Input on the PC
    --mode generic      PC sees a plain gamepad fed by Steam Input on the Deck
    --device <path>     Generic mode: read this /dev/input/eventN
    --screen            Also give the PC a second monitor (the Deck's screen)
                        and a touchscreen. Linux PCs; see `pc-setup`
    --usb3              Allow USB 3 speeds: smoother screen, needs a good cable

Exit while running: hold VIEW + MENU for 2 seconds, or quit from the Steam menu.
";

fn helper(args: &[String]) -> i32 {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("helper commands must run as root");
        return 1;
    }
    let id = |k: &str| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    match args.first().map(String::as_str) {
        Some("serve") if args.len() == 1 => service::serve(),
        // Direct use from a root shell, for debugging: same commands.
        Some("up" | "bind" | "down" | "ping") => {
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            service::run_command(&words, id("SUDO_UID"), id("SUDO_GID"))
        }
        Some("install-system") if args.len() == 2 => match gadget::install_system(&args[1]) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        Some("uninstall-system") if args.len() == 1 => match gadget::uninstall_system() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        _ => {
            eprintln!(
                "usage: deckjack helper serve|up generic|up clone|bind|down|ping|install-system <user>|uninstall-system"
            );
            2
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = &args[args.len().min(1)..];
    let code = match args.first().map(String::as_str) {
        Some("run") => {
            let mut opts = run::RunOpts {
                headless: false,
                device: None,
                mode: gadget::Mode::Clone,
                screen: false,
                usb3: false,
                menu: true,
            };
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--headless" => opts.headless = true,
                    "--screen" => opts.screen = true,
                    "--usb3" => opts.usb3 = true,
                    "--menu" => {}
                    "--device" => opts.device = it.next().map(PathBuf::from),
                    "--mode" => match it.next().and_then(|m| gadget::Mode::parse(m)) {
                        Some(m) => opts.mode = m,
                        None => {
                            eprintln!("--mode takes clone or generic");
                            exit(2);
                        }
                    },
                    other => {
                        eprintln!("unknown option {other}\n\n{USAGE}");
                        exit(2);
                    }
                }
            }
            // Any option means "start right away"; plain `run` (what the
            // Steam entry launches) shows the menu.
            opts.menu = rest.iter().all(|a| a == "--menu");
            run::run(opts)
        }
        Some("install") => install::install(rest.iter().any(|a| a == "--no-steam")),
        Some("uninstall") => install::uninstall(),
        Some("doctor") => install::doctor(),
        Some("pc-setup") => pcsetup::pc_setup(rest.iter().any(|a| a == "--remove")),
        Some("helper") => helper(rest),
        Some("preview") => preview(rest),
        Some("version" | "--version" | "-V") => {
            println!("deckjack {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("help" | "--help" | "-h") | None => {
            print!("{USAGE}");
            0
        }
        Some(other) => {
            eprintln!("unknown command {other}\n\n{USAGE}");
            2
        }
    };
    exit(code);
}

/// Render the status screen with a sample state (for docs and checking the
/// layout without a Deck).
fn preview(args: &[String]) -> i32 {
    use report::btn;
    let Some(out) = args.first() else {
        eprintln!("usage: deckjack preview <out.png> [clone|generic|screen|problem|menu]");
        return 2;
    };
    let mut st = ui::UiState {
        phase: ui::Phase::Connected,
        source: Some("Microsoft X-Box 360 pad 0 (Steam Input virtual pad)".into()),
        usb_state: "configured".into(),
        reports: 48213,
        exit_hold: 0.35,
        ..Default::default()
    };
    st.pad.set_button(btn::SOUTH, true);
    st.pad.set_button(btn::TR, true);
    st.pad.set_button(btn::SELECT, true);
    st.pad.set_button(btn::START, true);
    st.pad.hat_x = -1;
    st.pad.sticks = [-20000, 12000, 26000, -26000];
    st.pad.triggers = [9000, 30000];
    match args.get(1).map(String::as_str) {
        Some("generic") => st.mode = gadget::Mode::Generic,
        _ => {
            st.source = Some("Steam Deck Controller (raw passthrough)".into());
            st.pad.set_button(btn::EXTRA0 + 2, true);
            st.extras = Some(deck::DeckExtras {
                pads: [
                    deck::Touchpad {
                        x: -12000,
                        y: 8000,
                        touched: true,
                    },
                    deck::Touchpad::default(),
                ],
                gyro: [0; 3],
            });
        }
    }
    if args.get(1).is_some_and(|a| a == "screen") {
        st.screen =
            Some("Screen: the PC sees the monitor; enable it in its display settings".into());
    }
    if args.get(1).is_some_and(|a| a == "problem") {
        st.phase = ui::Phase::Problem("Turn on USB device mode".into(), helper::BIOS_HELP.into());
    }
    if args.get(1).is_some_and(|a| a == "menu") {
        st = ui::UiState {
            phase: ui::Phase::Menu,
            menu: Some(menu::MenuView::new(menu::Settings::default())),
            ..Default::default()
        };
    }
    let mut c = canvas::Canvas::new(1280, 800);
    ui::draw(&mut c, &st);
    match std::fs::write(out, c.to_png()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}
