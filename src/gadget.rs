//! Root-side USB gadget management: put the Deck's USB-C port into device
//! mode, create the gadget with configfs, and undo all of it.
//!
//! Everything here runs as root (through the `helper` subcommand). It takes
//! no input beyond fixed subcommands, so the sudoers rule can be exact.

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::deck;
use crate::report::{REPORT_DESCRIPTOR, REPORT_LEN};

pub const CONFIGFS: &str = "/sys/kernel/config";
pub const GADGET_DIR: &str = "/sys/kernel/config/usb_gadget/deckjack";
pub const UDC_CLASS: &str = "/sys/class/udc";
pub const ROLE_CLASS: &str = "/sys/class/usb_role";
pub const DEBUGFS_USB: &str = "/sys/kernel/debug/usb";
pub const FFS_MOUNT: &str = "/run/deckjack/ffs";
const STATE_DIR: &str = "/run/deckjack";
const STATE_FILE: &str = "/run/deckjack/port";
const PCI_DEVICES: &str = "/sys/bus/pci/devices";
const PCI_DRIVERS: &str = "/sys/bus/pci/drivers";
const HID_FUNCTION: &str = "hid.usb0";
const FFS_FUNCTION: &str = "ffs.deckjack";
const TOUCH_FUNCTION: &str = "ffs.djtouch";
const GUD_FUNCTION: &str = "ffs.djgud";
pub const TOUCH_MOUNT: &str = "/run/deckjack/touch";
pub const GUD_MOUNT: &str = "/run/deckjack/gud";

/// The Deck's USB-C controller (AMD Van Gogh dwc3). With DRD enabled in the
/// BIOS it is sometimes claimed by xhci_hcd (host only) instead of dwc3-pci.
const DWC3_PCI_ID: (u32, u32) = (0x1022, 0x163a);

/// pid.codes test VID/PID for generic mode. Fine for personal use.
pub const VENDOR_ID: u16 = 0x1209;
pub const PRODUCT_ID: u16 = 0x0001;
/// pid.codes PID reserved for GUD displays; the Linux driver binds to it.
pub const GUD_PRODUCT_ID: u16 = 0x4fb3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Plain HID gamepad (kernel f_hid).
    Generic,
    /// Byte-for-byte clone of the Deck controller (FunctionFS, served by `run`).
    Clone,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "generic" => Some(Mode::Generic),
            "clone" => Some(Mode::Clone),
            _ => None,
        }
    }
}

fn write_str(path: impl AsRef<Path>, s: &str) -> io::Result<()> {
    let path = path.as_ref();
    fs::write(path, s).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

fn read_trim(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// USB device controllers present. Empty means the port can't do device
/// mode (yet).
pub fn udcs() -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(UDC_CLASS)
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

pub fn udc_state(udc: &str) -> Option<String> {
    read_trim(Path::new(UDC_CLASS).join(udc).join("state"))
}

// ---------------------------------------------------------------------------
// Port preparation

/// The Deck's USB-C controller on the PCI bus and the driver bound to it.
pub fn usb_c_controller() -> Option<(String, Option<String>)> {
    for e in fs::read_dir(PCI_DEVICES).ok()?.flatten() {
        let p = e.path();
        let id = |f: &str| {
            read_trim(p.join(f))
                .and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        };
        if (id("vendor"), id("device")) == (Some(DWC3_PCI_ID.0), Some(DWC3_PCI_ID.1)) {
            let driver = fs::read_link(p.join("driver"))
                .ok()
                .and_then(|l| l.file_name().map(|n| n.to_string_lossy().into_owned()));
            return Some((e.file_name().to_string_lossy().into_owned(), driver));
        }
    }
    None
}

fn pci_bind(driver: &str, addr: &str) -> io::Result<()> {
    write_str(Path::new(PCI_DRIVERS).join(driver).join("bind"), addr)
}

fn pci_unbind(driver: &str, addr: &str) -> io::Result<()> {
    write_str(Path::new(PCI_DRIVERS).join(driver).join("unbind"), addr)
}

/// Role-switch knobs some kernels expose for dwc3.
#[derive(Debug, Clone)]
pub struct RoleSwitch {
    pub path: PathBuf,
    pub method: &'static str,
}

pub fn role_switches() -> Vec<RoleSwitch> {
    let mut v = Vec::new();
    let scan = |dir: &str,
                want: fn(&str) -> bool,
                file: &str,
                method: &'static str,
                v: &mut Vec<RoleSwitch>| {
        if let Ok(d) = fs::read_dir(dir) {
            for e in d.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let p = e.path().join(file);
                if want(&name) && p.exists() {
                    v.push(RoleSwitch { path: p, method });
                }
            }
        }
    };
    scan(
        ROLE_CLASS,
        |n| n.contains("dwc3"),
        "role",
        "usb_role",
        &mut v,
    );
    scan(
        DEBUGFS_USB,
        |n| n.starts_with("dwc3"),
        "mode",
        "debugfs",
        &mut v,
    );
    v
}

pub fn read_role(r: &RoleSwitch) -> Option<String> {
    read_trim(&r.path)
}

fn wait_for_udc(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while udcs().is_empty() {
        if Instant::now() > deadline {
            return false;
        }
        sleep(Duration::from_millis(50));
    }
    true
}

/// Get a UDC to appear, recording what we changed so `restore_port` can put
/// it back exactly.
fn prepare_port() -> io::Result<()> {
    fs::create_dir_all(STATE_DIR)?;
    fs::set_permissions(STATE_DIR, fs::Permissions::from_mode(0o700))?;
    let mut state = String::new();
    let _ = Command::new("modprobe").arg("dwc3-pci").status();

    if udcs().is_empty()
        && let Some((addr, driver)) = usb_c_controller()
    {
        match driver.as_deref() {
            Some("xhci_hcd") => {
                crate::log!("{addr}: xhci_hcd -> dwc3-pci");
                pci_unbind("xhci_hcd", &addr)?;
                if let Err(e) = pci_bind("dwc3-pci", &addr) {
                    let _ = pci_bind("xhci_hcd", &addr);
                    return Err(io::Error::other(format!("binding dwc3-pci failed: {e}")));
                }
                state += &format!("pci_from_xhci={addr}\n");
            }
            None => {
                crate::log!("{addr}: unbound -> dwc3-pci");
                pci_bind("dwc3-pci", &addr)?;
                state += &format!("pci_from_none={addr}\n");
            }
            Some(_) => {}
        }
        wait_for_udc(Duration::from_secs(3));
    }

    if udcs().is_empty() {
        if !Path::new(DEBUGFS_USB).exists() {
            let _ = Command::new("mount")
                .args(["-t", "debugfs", "none", "/sys/kernel/debug"])
                .status();
        }
        if let Some(r) = role_switches().first() {
            let prev = read_role(r).unwrap_or_default();
            let prev = prev.split_whitespace().next().unwrap_or("host").to_string();
            if prev != "device" {
                write_str(&r.path, "device")?;
                crate::log!("{} {} -> device", r.method, prev);
                state += &format!("role={}\nrole_prev={prev}\n", r.path.display());
                wait_for_udc(Duration::from_secs(3));
            }
        }
    }
    write_str(STATE_FILE, &state)
}

fn restore_port() {
    let Some(saved) = fs::read_to_string(STATE_FILE).ok() else {
        return;
    };
    let get = |k: &str| {
        saved
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")).map(str::to_string))
    };
    if let (Some(path), Some(prev)) = (get("role"), get("role_prev")) {
        let known = role_switches().iter().any(|r| r.path == Path::new(&path));
        let prev = if matches!(prev.as_str(), "host" | "device" | "none" | "otg") {
            prev
        } else {
            "host".into()
        };
        if known && let Err(e) = write_str(&path, &prev) {
            crate::log!("could not restore role: {e}");
        }
    }
    // Only ever touch the controller we would have picked ourselves.
    let ours = usb_c_controller().map(|(a, _)| a);
    if let Some(addr) = get("pci_from_xhci").filter(|a| Some(a) == ours.as_ref()) {
        let _ = pci_unbind("dwc3-pci", &addr);
        match pci_bind("xhci_hcd", &addr) {
            Ok(()) => crate::log!("{addr}: back to xhci_hcd"),
            Err(e) => crate::log!("{addr}: could not rebind xhci_hcd: {e}"),
        }
    }
    if let Some(addr) = get("pci_from_none").filter(|a| Some(a) == ours.as_ref()) {
        let _ = pci_unbind("dwc3-pci", &addr);
    }
    let _ = fs::remove_file(STATE_FILE);
}

// ---------------------------------------------------------------------------
// Gadget

fn ensure_configfs() -> io::Result<()> {
    let _ = Command::new("modprobe").arg("libcomposite").status();
    let gadget_root = Path::new(CONFIGFS).join("usb_gadget");
    if !gadget_root.exists() {
        let _ = Command::new("mount")
            .args(["-t", "configfs", "none", CONFIGFS])
            .status();
    }
    if !gadget_root.exists() {
        return Err(io::Error::other(
            "configfs usb_gadget is unavailable (libcomposite missing?)",
        ));
    }
    Ok(())
}

fn hidg_node(function_dir: &Path) -> io::Result<PathBuf> {
    let dev = read_trim(function_dir.join("dev"))
        .ok_or_else(|| io::Error::other("hid function has no dev number"))?;
    let (maj, min) = dev
        .split_once(':')
        .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
        .ok_or_else(|| io::Error::other(format!("bad dev number {dev}")))?;
    let want = libc::makedev(maj, min);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(d) = fs::read_dir("/dev") {
            for e in d.flatten() {
                if e.file_name().to_string_lossy().starts_with("hidg")
                    && let Ok(m) = e.metadata()
                    && m.rdev() == want
                {
                    return Ok(e.path());
                }
            }
        }
        if Instant::now() > deadline {
            return Err(io::Error::other(format!("no /dev/hidg* node for {dev}")));
        }
        sleep(Duration::from_millis(50));
    }
}

fn chown(p: &Path, uid: u32, gid: u32) -> io::Result<()> {
    std::os::unix::fs::chown(p, Some(uid), Some(gid))
}

/// Optional extras on top of the controller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpOpts {
    /// Second screen: a GUD display and a touchscreen (both FunctionFS,
    /// served by `run`).
    pub screen: bool,
    /// Allow USB 3 (SuperSpeed). Off by default: USB 2 is plenty for the
    /// controller and far more tolerant of cables.
    pub usb3: bool,
}

impl UpOpts {
    /// Helper-protocol words, e.g. ["screen", "usb3"].
    pub fn words(&self) -> Vec<&'static str> {
        let mut w = Vec::new();
        if self.screen {
            w.push("screen");
        }
        if self.usb3 {
            w.push("usb3");
        }
        w
    }

    /// Strict parser for the helper: each known word at most once.
    pub fn parse(words: &[&str]) -> Option<UpOpts> {
        let mut o = UpOpts::default();
        for w in words {
            let flag = match *w {
                "screen" => &mut o.screen,
                "usb3" => &mut o.usb3,
                _ => return None,
            };
            if *flag {
                return None;
            }
            *flag = true;
        }
        Some(o)
    }
}

pub struct UpResult {
    /// Generic mode without extras: /dev/hidgN, already bound to the UDC.
    pub hidg: Option<PathBuf>,
    /// Clone mode: FunctionFS mount point for the controller.
    pub ffs: Option<PathBuf>,
    /// Screen: FunctionFS mount points for the touchscreen and the display.
    pub touch: Option<PathBuf>,
    pub gud: Option<PathBuf>,
    /// Set when already bound. Otherwise `run` writes the FunctionFS
    /// descriptors and then asks for `bind`.
    pub udc: Option<String>,
}

fn no_udc() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "no USB device controller: set BIOS > Advanced > USB Configuration > USB Dual Role Device to DRD",
    )
}

/// Create a FunctionFS function, link it into the config and mount it.
fn add_ffs(g: &Path, function: &str, mnt: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let f = g.join("functions").join(function);
    fs::create_dir(&f)?;
    std::os::unix::fs::symlink(&f, g.join("configs/c.1").join(function))?;
    fs::create_dir_all(mnt)?;
    fs::set_permissions(STATE_DIR, fs::Permissions::from_mode(0o755))?;
    mount_ffs(function.trim_start_matches("ffs."), mnt, uid, gid)
}

/// Bring the gadget up. `uid`/`gid` get access to the device node / mounts.
pub fn up(mode: Mode, opts: UpOpts, uid: u32, gid: u32) -> io::Result<UpResult> {
    down(); // idempotent: clear leftovers from a crash
    prepare_port()?;
    if udcs().is_empty() {
        return Err(no_udc());
    }
    ensure_configfs()?;

    let g = Path::new(GADGET_DIR);
    fs::create_dir(g)?;
    let s = g.join("strings/0x409");
    fs::create_dir_all(&s)?;
    let c = g.join("configs/c.1");
    fs::create_dir_all(c.join("strings/0x409"))?;
    write_str(g.join("bcdUSB"), "0x0200")?;
    write_str(c.join("MaxPower"), "100")?;
    // The Deck has its own battery: report self-powered.
    let _ = write_str(c.join("bmAttributes"), "0xc0");
    // USB 2 unless asked: the controller needs very little bandwidth, and
    // marginal cables fail at USB 3 speeds with periodic disconnects.
    let _ = write_str(
        g.join("max_speed"),
        if opts.usb3 {
            "super-speed"
        } else {
            "high-speed"
        },
    );

    let mut r = UpResult {
        hidg: None,
        ffs: None,
        touch: None,
        gud: None,
        udc: None,
    };
    // Functions are numbered in link order: the controller's interfaces
    // come first, exactly where the PC's Steam expects them.
    match mode {
        Mode::Generic => {
            // The Linux GUD display driver only binds to a few IDs; pid.codes
            // 1209:4fb3 is the one set aside for GUD displays.
            let pid = if opts.screen {
                GUD_PRODUCT_ID
            } else {
                PRODUCT_ID
            };
            write_str(g.join("idVendor"), &format!("0x{VENDOR_ID:04x}"))?;
            write_str(g.join("idProduct"), &format!("0x{pid:04x}"))?;
            write_str(g.join("bcdDevice"), "0x0100")?;
            write_str(s.join("manufacturer"), "deckjack")?;
            write_str(s.join("product"), "DeckJack Gamepad")?;
            write_str(s.join("serialnumber"), "deckjack-0001")?;
            write_str(c.join("strings/0x409/configuration"), "Gamepad")?;

            let f = g.join("functions").join(HID_FUNCTION);
            fs::create_dir(&f)?;
            write_str(f.join("protocol"), "0")?;
            write_str(f.join("subclass"), "0")?;
            write_str(f.join("report_length"), &REPORT_LEN.to_string())?;
            fs::write(f.join("report_desc"), REPORT_DESCRIPTOR)?;
            let _ = fs::write(f.join("no_out_endpoint"), "1");
            std::os::unix::fs::symlink(&f, c.join(HID_FUNCTION))?;
        }
        Mode::Clone => {
            let id = deck::find().unwrap_or_else(deck::default_identity);
            write_str(g.join("idVendor"), &format!("0x{:04x}", deck::VALVE))?;
            write_str(g.join("idProduct"), &format!("0x{:04x}", deck::DECK_PID))?;
            write_str(g.join("bcdDevice"), &format!("0x{:04x}", id.bcd_device))?;
            write_str(s.join("manufacturer"), &id.manufacturer)?;
            write_str(s.join("product"), &id.product)?;
            if !id.serial.is_empty() {
                write_str(s.join("serialnumber"), &id.serial)?;
            }
            write_str(
                c.join("strings/0x409/configuration"),
                "Steam Deck Controller",
            )?;
            let mnt = Path::new(FFS_MOUNT);
            add_ffs(g, FFS_FUNCTION, mnt, uid, gid)?;
            r.ffs = Some(mnt.to_path_buf());
        }
    }
    if opts.screen {
        add_ffs(g, TOUCH_FUNCTION, Path::new(TOUCH_MOUNT), uid, gid)?;
        add_ffs(g, GUD_FUNCTION, Path::new(GUD_MOUNT), uid, gid)?;
        r.touch = Some(TOUCH_MOUNT.into());
        r.gud = Some(GUD_MOUNT.into());
    }
    if mode == Mode::Generic && !opts.screen {
        let b = bind(uid, gid)?;
        r.udc = Some(b.udc);
        r.hidg = b.hidg;
    }
    Ok(r)
}

fn cstr(s: &str) -> std::ffi::CString {
    std::ffi::CString::new(s).expect("no NUL in path")
}

fn mount_ffs(instance: &str, mnt: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let src = cstr(instance);
    let target = cstr(&mnt.to_string_lossy());
    let fstype = cstr("functionfs");
    let opts = cstr(&format!(
        "uid={uid},gid={gid},rmode=0700,fmode=0600,mode=0700"
    ));
    // SAFETY: all pointers are valid NUL-terminated strings for the call.
    let r = unsafe {
        libc::mount(
            src.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            0,
            opts.as_ptr().cast(),
        )
    };
    if r != 0 {
        return Err(io::Error::other(format!(
            "mounting functionfs: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

pub struct Bound {
    pub udc: String,
    /// Generic mode: the gamepad's /dev/hidgN, owned by the user.
    pub hidg: Option<PathBuf>,
}

/// Attach the gadget to the port. FunctionFS descriptors must already be
/// written (`run` does that between `up` and `bind`).
pub fn bind(uid: u32, gid: u32) -> io::Result<Bound> {
    let udc = udcs().into_iter().next().ok_or_else(no_udc)?;
    write_str(Path::new(GADGET_DIR).join("UDC"), &udc)?;
    crate::log!("gadget bound to {udc}");
    let f = Path::new(GADGET_DIR).join("functions").join(HID_FUNCTION);
    let hidg = if f.exists() {
        // f_hid creates /dev/hidgN when the gadget binds.
        let hidg = hidg_node(&f)?;
        chown(&hidg, uid, gid)?;
        fs::set_permissions(&hidg, fs::Permissions::from_mode(0o600))?;
        Some(hidg)
    } else {
        None
    };
    Ok(Bound { udc, hidg })
}

fn retry_remove(f: impl Fn() -> io::Result<()>, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match f() {
            Ok(()) => return,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) if Instant::now() > deadline => {
                crate::log!("teardown {what}: {e}");
                return;
            }
            // FunctionFS stays busy until `run` closes its files.
            Err(_) => sleep(Duration::from_millis(50)),
        }
    }
}

const FUNCTIONS: [&str; 4] = [HID_FUNCTION, FFS_FUNCTION, TOUCH_FUNCTION, GUD_FUNCTION];

/// Tear everything down. Never fails; logs what it could not undo.
pub fn down() {
    let g = Path::new(GADGET_DIR);
    if g.exists() {
        let _ = fs::write(g.join("UDC"), "\n");
        for f in FUNCTIONS {
            retry_remove(|| fs::remove_file(g.join("configs/c.1").join(f)), f);
        }
    }
    for m in [FFS_MOUNT, TOUCH_MOUNT, GUD_MOUNT] {
        if Path::new(m).exists() {
            let target = cstr(m);
            // SAFETY: valid NUL-terminated path.
            unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) };
            let _ = fs::remove_dir(m);
        }
    }
    if g.exists() {
        for f in FUNCTIONS {
            retry_remove(|| fs::remove_dir(g.join("functions").join(f)), f);
        }
        for d in [
            "configs/c.1/strings/0x409",
            "configs/c.1",
            "strings/0x409",
            "",
        ] {
            retry_remove(|| fs::remove_dir(g.join(d)), "gadget");
        }
    }
    restore_port();
}

// ---------------------------------------------------------------------------
// System install (root): binary into a root-owned dir + an exact sudoers rule

pub const INSTALL_DIR: &str = "/home/.deckjack";
pub const INSTALLED_BIN: &str = "/home/.deckjack/bin/deckjack";
/// Only used by versions before 0.2; removed on install.
pub const SUDOERS_FILE: &str = "/etc/sudoers.d/deckjack";

fn valid_username(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 32
        && u.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn install_system(user: &str) -> io::Result<()> {
    if !valid_username(user) || user == "root" {
        return Err(io::Error::other(format!(
            "refusing to install for user {user:?}"
        )));
    }
    let me = std::env::current_exe()?;
    let bin_dir = Path::new(INSTALL_DIR).join("bin");
    fs::create_dir_all(&bin_dir)?;
    for d in [Path::new(INSTALL_DIR), bin_dir.as_path()] {
        chown_root(d)?;
        fs::set_permissions(d, fs::Permissions::from_mode(0o755))?;
    }
    if me != Path::new(INSTALLED_BIN) {
        let tmp = bin_dir.join(".deckjack.new");
        fs::copy(&me, &tmp)?;
        chown_root(&tmp)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
        fs::rename(&tmp, INSTALLED_BIN)?;
    }

    // Older versions used a sudo rule; Game Mode can't use sudo, so the
    // helper is now a socket-activated systemd service.
    let _ = fs::remove_file(SUDOERS_FILE);
    crate::service::install_units(user)
}

pub fn uninstall_system() -> io::Result<()> {
    down();
    crate::service::uninstall_units();
    for f in [SUDOERS_FILE, "/etc/sudoers.d/.deckjack.new"] {
        match fs::remove_file(f) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    match fs::remove_dir_all(INSTALL_DIR) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn chown_root(p: &Path) -> io::Result<()> {
    std::os::unix::fs::chown(p, Some(0), Some(0))
}
