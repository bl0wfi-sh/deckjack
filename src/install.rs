//! `deckjack install` / `uninstall` (run as the normal user, in Desktop Mode)
//! and `deckjack doctor`.

use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::Command;

use crate::gadget;
use crate::input;
use crate::steam;

fn current_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "deck".into())
}

fn ask(q: &str, default_yes: bool) -> bool {
    print!("{q} [{}] ", if default_yes { "Y/n" } else { "y/N" });
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line).is_err() {
        return default_yes;
    }
    match line.trim().to_ascii_lowercase().as_str() {
        "" => default_yes,
        a => a.starts_with('y'),
    }
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

fn sudo_self(args: &[&str]) -> io::Result<bool> {
    let me = std::env::current_exe()?;
    Ok(Command::new("sudo").arg(me).args(args).status()?.success())
}

/// Close Steam if needed, then run `f` on each Steam account.
fn with_steam_closed(f: impl Fn(&Path) -> io::Result<String>) -> bool {
    let dirs = steam::user_config_dirs();
    if dirs.is_empty() {
        println!("  No Steam account found under ~/.local/share/Steam/userdata; skipping.");
        return false;
    }
    let was_running = steam::steam_running();
    if was_running {
        println!("  Steam has to close briefly so its library file can be edited.");
        if !ask("  Close Steam now?", true) {
            println!("  Skipped. Re-run this later with Steam closed.");
            return false;
        }
        if !steam::shutdown_steam() {
            println!("  Steam didn't close in time; skipping. Re-run this with Steam closed.");
            return false;
        }
    }
    for d in &dirs {
        match f(d) {
            Ok(msg) => println!("  {msg}"),
            Err(e) => println!("  {}: {e}", d.display()),
        }
    }
    if was_running {
        let _ = Command::new("setsid")
            .args(["steam"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        println!("  Restarting Steam.");
    }
    true
}

pub fn install(no_steam: bool) -> i32 {
    if is_root() {
        eprintln!("Run `deckjack install` as your normal user (it uses sudo itself).");
        return 1;
    }
    let user = current_user();
    println!("DeckJack installer\n");
    println!("1. System part (needs your sudo password):");
    println!("   - copies deckjack to {}", gadget::INSTALLED_BIN);
    println!("   - adds a systemd helper service, reachable only by user {user},");
    println!("     so the Steam launcher can switch USB modes (Game Mode can't use sudo).");
    println!("     It accepts exactly: up generic, up clone, bind, down.");
    println!("   If you've never set a password on this Deck, run `passwd` first.\n");
    match sudo_self(&["helper", "install-system", &user]) {
        Ok(true) => println!("   Done.\n"),
        Ok(false) => {
            eprintln!("   System install failed (see above).");
            return 1;
        }
        Err(e) => {
            eprintln!("   Couldn't run sudo: {e}");
            return 1;
        }
    }

    if no_steam {
        println!("2. Skipping Steam library entry (--no-steam).");
    } else {
        println!("2. Adding to your Steam library:");
        println!("   \"DeckJack\"          - PC sees the Deck's own controller (recommended)");
        println!("   \"DeckJack Generic\"  - PC sees a plain gamepad (fallback)");
        with_steam_closed(|d| {
            steam::add_shortcuts(d, Path::new(gadget::INSTALLED_BIN))
                .map(|added| format!("added {} entries for account {}", added.len(), account(d)))
        });
    }

    println!();
    if gadget::udcs().is_empty() {
        println!("Reminder: device mode needs a one-time BIOS change (if not done yet):");
        println!("  shut down, hold VOLUME UP + POWER, Setup Utility >");
        println!("  Advanced > USB Configuration > USB Dual Role Device > DRD.\n");
    }
    println!("All set. In Game Mode, launch \"DeckJack\" from your library, then plug");
    println!("the Deck into your PC with a USB-C data cable.");
    0
}

fn account(config_dir: &Path) -> String {
    config_dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn uninstall() -> i32 {
    if is_root() {
        eprintln!("Run `deckjack uninstall` as your normal user.");
        return 1;
    }
    println!("Removing the Steam library entries:");
    with_steam_closed(|d| {
        steam::remove_shortcuts(d, Path::new(gadget::INSTALLED_BIN))
            .map(|n| format!("account {}: removed {n}", account(d)))
    });
    println!("Removing system files (needs sudo):");
    match sudo_self(&["helper", "uninstall-system"]) {
        Ok(true) => {
            println!("Done. Logs remain in ~/.local/state/deckjack if you want them.");
            0
        }
        _ => {
            eprintln!("System uninstall failed.");
            1
        }
    }
}

pub fn doctor() -> i32 {
    let ok = |b: bool| if b { "ok  " } else { "FAIL" };
    println!("deckjack {} doctor\n", env!("CARGO_PKG_VERSION"));

    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    println!("kernel        {}", kernel.trim());
    let product = std::fs::read_to_string("/sys/class/dmi/id/product_name").unwrap_or_default();
    println!("hardware      {}", product.trim());

    println!("\nUSB device mode");
    match gadget::usb_c_controller() {
        Some((addr, drv)) => println!(
            "  [info] USB-C controller {addr} driver: {} {}",
            drv.as_deref().unwrap_or("none"),
            match drv.as_deref() {
                Some("dwc3-pci") => "(device mode capable)",
                Some("xhci_hcd") => "(host only; deckjack switches it to dwc3-pci while running)",
                _ => "",
            }
        ),
        None => println!("  [info] no 1022:163a USB-C controller (not a Steam Deck?)"),
    }
    let udcs = gadget::udcs();
    println!(
        "  [{}] device controllers: {}",
        ok(!udcs.is_empty()),
        if udcs.is_empty() {
            "none".into()
        } else {
            udcs.join(", ")
        }
    );
    for u in &udcs {
        println!(
            "         {u} state: {}",
            gadget::udc_state(u).unwrap_or_default()
        );
    }
    let roles = gadget::role_switches();
    if roles.is_empty() {
        println!("  [info] no visible dwc3 role switch (debugfs needs root to list)");
    }
    for r in &roles {
        println!(
            "  [info] {} {} = {}",
            r.method,
            r.path.display(),
            gadget::read_role(r).unwrap_or_default()
        );
    }
    if udcs.is_empty() && roles.is_empty() {
        println!("         -> BIOS: Advanced > USB Configuration > USB Dual Role Device = DRD");
    }
    let configfs = Path::new(gadget::CONFIGFS).join("usb_gadget").exists();
    println!(
        "  [{}] configfs usb_gadget (root loads libcomposite on demand)",
        if configfs { "ok  " } else { "info" }
    );
    println!(
        "  [info] gadget currently {}",
        if Path::new(gadget::GADGET_DIR).exists() {
            "UP"
        } else {
            "down"
        }
    );

    println!("\nInstall");
    let bin = Path::new(gadget::INSTALLED_BIN).exists();
    println!("  [{}] {}", ok(bin), gadget::INSTALLED_BIN);
    match crate::helper::ping() {
        Ok(()) => println!(
            "  [ok  ] helper service reachable ({})",
            crate::service::SOCKET
        ),
        Err(e) => println!(
            "  [FAIL] helper service ({}): {e} -> run ./deckjack install",
            crate::service::SOCKET
        ),
    }
    if Path::new(gadget::SUDOERS_FILE).exists() {
        println!(
            "  [info] old sudo rule {} still present (install removes it)",
            gadget::SUDOERS_FILE
        );
    }
    let dirs = steam::user_config_dirs();
    let exe_q = format!("\"{}\"", gadget::INSTALLED_BIN);
    for d in &dirs {
        let has = std::fs::read(d.join("shortcuts.vdf"))
            .map(|b| b.windows(exe_q.len()).any(|w| w == exe_q.as_bytes()))
            .unwrap_or(false);
        println!(
            "  [{}] Steam library entry (account {})",
            ok(has),
            account(d)
        );
    }

    println!("\nDeck controller (clone mode)");
    match crate::deck::find() {
        None => println!("  [FAIL] 28de:1205 not found on the USB bus"),
        Some(d) => {
            println!("  [ok  ] {} at {}", d.product, d.sysfs.display());
            for i in &d.interfaces {
                let readable = i.hidraw.as_ref().map(|p| std::fs::File::open(p).is_ok());
                println!(
                    "         interface {} class {}/{}/{}  report desc {} bytes  {}{}",
                    i.number,
                    i.class,
                    i.subclass,
                    i.protocol,
                    i.report_desc.len(),
                    i.hidraw
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "no hidraw".into()),
                    match readable {
                        Some(true) => " (readable)",
                        Some(false) => " (NOT readable)",
                        None => "",
                    }
                );
            }
            for (n, class) in &d.skipped {
                println!("         interface {n} class {class}  (not HID: left out of the clone)");
            }
        }
    }

    println!("\nInput devices for generic mode (best first)");
    let (c, errs) = input::candidates();
    if c.is_empty() {
        println!("  none readable");
    }
    for (i, c) in c.iter().enumerate() {
        println!(
            "  {} {}  {:04x}:{:04x}  {}  [{}]",
            if i == 0 { "*" } else { " " },
            c.path.display(),
            c.vendor,
            c.product,
            c.name,
            c.kind()
        );
    }
    if !errs.is_empty() {
        println!(
            "  ({} input devices not readable as this user; normal for keyboards etc.)",
            errs.len()
        );
    }
    if let Some(p) = crate::logging::log_path() {
        println!("\nLog: {}", p.display());
    }
    0
}
