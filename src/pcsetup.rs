//! `deckjack pc-setup`: run once, as root, on a Linux PC that should use the
//! Deck as a second screen in clone mode.
//!
//! The kernel's GUD display driver only binds to a few USB IDs. In generic
//! mode DeckJack uses one of them, but in clone mode the device must keep
//! the Steam Deck controller's ID (28de:1205) for Steam to recognise it, so
//! the driver has to be told to accept that ID too. A udev rule does that
//! whenever the Deck is plugged in. Real Valve controllers have no
//! vendor-specific interface, so the rule never matches anything else.

use std::fs;
use std::path::Path;
use std::process::Command;

const RULE_FILE: &str = "/etc/udev/rules.d/70-deckjack.rules";
const NEW_ID: &str = "/sys/bus/usb/drivers/gud/new_id";
const REMOVE_ID: &str = "/sys/bus/usb/drivers/gud/remove_id";
const ID: &str = "28de 1205 ff";

fn rule() -> String {
    format!(
        "# DeckJack second screen (deckjack pc-setup). In clone mode the screen shares\n\
         # the Steam Deck controller's USB ID; let the gud display driver accept it.\n\
         ACTION==\"add\", SUBSYSTEM==\"usb\", ENV{{DEVTYPE}}==\"usb_device\", \
         ATTR{{idVendor}}==\"28de\", ATTR{{idProduct}}==\"1205\", \
         RUN+=\"/bin/sh -c 'modprobe gud; echo {ID} > {NEW_ID} 2>/dev/null; true'\"\n"
    )
}

fn sh(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .status()
        .is_ok_and(|s| s.success())
}

pub fn pc_setup(remove: bool) -> i32 {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("Run this on the PC as root: sudo ./deckjack pc-setup");
        return 1;
    }
    if remove {
        let _ = fs::remove_file(RULE_FILE);
        sh("udevadm", &["control", "--reload"]);
        let _ = fs::write(REMOVE_ID, "28de 1205");
        println!("Removed {RULE_FILE}.");
        return 0;
    }
    if !sh("modprobe", &["gud"]) {
        eprintln!(
            "This kernel has no `gud` module (Generic USB Display), so it can't use the\n\
             Deck as a screen. Most distributions include it; check with `modinfo gud`."
        );
        return 1;
    }
    if let Err(e) = fs::write(RULE_FILE, rule()) {
        eprintln!("writing {RULE_FILE}: {e}");
        return 1;
    }
    sh("udevadm", &["control", "--reload"]);
    // Apply now as well; "File exists" just means it already was.
    if let Err(e) = fs::write(NEW_ID, ID)
        && e.raw_os_error() != Some(libc::EEXIST)
        && Path::new(NEW_ID).exists()
    {
        eprintln!("{NEW_ID}: {e}");
    }
    println!(
        "Done. In clone mode with the screen on, the Deck now shows up as a monitor\n\
         called \"DeckJack\" (generic mode never needed this).\n\
         \n\
         Touch: tell your desktop which monitor the \"DeckJack\" touchscreen belongs to.\n\
         KDE: System Settings > Touchscreen > Target display. GNOME usually matches\n\
         it by size. X11: xinput map-to-output <touchscreen id> <output name>.\n\
         \n\
         Undo with: sudo ./deckjack pc-setup --remove"
    );
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn rule_is_one_line_with_the_id() {
        let r = super::rule();
        let lines: Vec<_> = r.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("echo 28de 1205 ff > /sys/bus/usb/drivers/gud/new_id"));
    }
}
