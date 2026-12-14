//! Client side of the root helper. `run` asks the socket-activated service
//! (see service.rs) to switch USB modes, or calls the gadget code directly
//! when already root (handy over SSH while developing).

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::gadget::{self, Mode};
use crate::service;

pub struct Problem {
    pub title: String,
    pub body: String,
}

pub fn problem(title: &str, body: &str) -> Problem {
    Problem {
        title: title.into(),
        body: body.into(),
    }
}

pub const BIOS_HELP: &str = "The Deck's USB-C port is in host-only mode, so it can't act as a controller.\n\
\n\
One-time fix: shut the Deck down, hold VOLUME UP and press POWER, choose Setup Utility, \
then Advanced > USB Configuration > USB Dual Role Device > DRD. Save and exit.\n\
\n\
Normal USB devices and docks keep working in DRD mode.";

const REINSTALL: &str =
    "In Desktop Mode, open Konsole where you downloaded deckjack and run:\n./deckjack install";

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

fn io_problem(e: &io::Error) -> Problem {
    if e.kind() == io::ErrorKind::NotFound {
        problem("Turn on USB device mode", BIOS_HELP)
    } else {
        problem("USB setup failed", &e.to_string())
    }
}

/// Exit code, KEY=value results, and log lines from one helper exchange.
type Reply = (i32, Vec<(String, String)>, Vec<String>);

/// One request/response exchange with the helper service.
fn exchange(cmd: &str) -> io::Result<Reply> {
    let mut s = UnixStream::connect(service::SOCKET)?;
    // `down` can wait several seconds for FunctionFS to be released.
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    s.write_all(format!("{cmd}\n").as_bytes())?;
    s.shutdown(std::net::Shutdown::Write)?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    let mut code = None;
    let mut kv = Vec::new();
    let mut logs = Vec::new();
    for line in out.lines() {
        if let Some(c) = line.strip_prefix("EXIT ") {
            code = c.trim().parse().ok();
        } else if let Some((k, v)) = line.split_once('=')
            && matches!(k, "HIDG" | "FFS" | "UDC")
        {
            kv.push((k.to_string(), v.trim().to_string()));
        } else if !line.is_empty() {
            logs.push(line.to_string());
        }
    }
    let code = code.ok_or_else(|| io::Error::other("helper ended without a result"))?;
    Ok((code, kv, logs))
}

/// Run a helper command and return its `KEY=value` results.
fn call(cmd: &str) -> Result<Vec<(String, String)>, Problem> {
    if !Path::new(gadget::INSTALLED_BIN).exists() {
        return Err(problem("DeckJack isn't installed", REINSTALL));
    }
    if !service::socket_present() {
        return Err(problem(
            "DeckJack's helper service is missing",
            &format!("This can happen after updating from an older deckjack version.\n{REINSTALL}"),
        ));
    }
    let (code, kv, logs) = match exchange(cmd) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return Err(problem(
                "Permission missing",
                &format!("This user can't reach deckjack's helper service.\n{REINSTALL}"),
            ));
        }
        Err(e) => {
            return Err(problem(
                "Couldn't reach deckjack's helper service",
                &e.to_string(),
            ));
        }
    };
    for line in &logs {
        crate::log!("helper: {line}");
    }
    match code {
        0 => Ok(kv),
        3 => Err(problem("Turn on USB device mode", BIOS_HELP)),
        _ => {
            let last = logs
                .last()
                .cloned()
                .unwrap_or_else(|| format!("helper exit code {code}"));
            Err(problem("USB setup failed", &last))
        }
    }
}

/// For `doctor`: can this user reach the helper?
pub fn ping() -> Result<(), String> {
    match exchange("ping") {
        Ok((0, _, _)) => Ok(()),
        Ok((c, _, logs)) => Err(format!("exit {c}: {}", logs.join("; "))),
        Err(e) => Err(e.to_string()),
    }
}

fn field(kv: &[(String, String)], k: &str) -> Option<String> {
    kv.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone())
}

pub struct Up {
    pub hidg: Option<PathBuf>,
    pub ffs: Option<PathBuf>,
    pub udc: Option<String>,
}

pub fn up(mode: Mode) -> Result<Up, Problem> {
    if is_root() {
        return gadget::up(mode, 0, 0)
            .map(|r| Up {
                hidg: r.hidg,
                ffs: r.ffs,
                udc: r.udc,
            })
            .map_err(|e| {
                gadget::down();
                io_problem(&e)
            });
    }
    let kv = call(if mode == Mode::Clone {
        "up clone"
    } else {
        "up generic"
    })?;
    let up = Up {
        hidg: field(&kv, "HIDG").map(PathBuf::from),
        ffs: field(&kv, "FFS").map(PathBuf::from),
        udc: field(&kv, "UDC"),
    };
    let complete = match mode {
        Mode::Generic => up.hidg.is_some() && up.udc.is_some(),
        Mode::Clone => up.ffs.is_some(),
    };
    if !complete {
        return Err(problem(
            "USB setup failed",
            "the helper didn't report the device paths",
        ));
    }
    Ok(up)
}

pub fn bind() -> Result<String, Problem> {
    if is_root() {
        return gadget::bind().map_err(|e| io_problem(&e));
    }
    field(&call("bind")?, "UDC").ok_or_else(|| problem("USB setup failed", "bind reported no UDC"))
}

pub fn down() {
    if is_root() {
        gadget::down();
        return;
    }
    if let Err(p) = call("down") {
        crate::log!("helper down failed: {}: {}", p.title, p.body);
    }
}

/// Start teardown without waiting. Clone mode uses this so its threads,
/// blocked in USB transfers, get released by the unbind while we wait.
pub struct Pending(std::thread::JoinHandle<()>);

pub fn down_async() -> Pending {
    Pending(std::thread::spawn(down))
}

impl Pending {
    pub fn wait(self) {
        let _ = self.0.join();
    }
}
