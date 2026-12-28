//! Root helper as a socket-activated systemd service.
//!
//! Games launched from Steam's Game Mode run with the "no new privileges"
//! flag, so `sudo` can't work there. Instead, install sets up
//! `deckjack-helper.socket` (owned by the Deck user, mode 0600); for each
//! connection systemd starts `deckjack helper serve` as root with the
//! connection as stdin/stdout. The protocol is one command line in, then
//! log lines, `KEY=value` results and a final `EXIT <code>` out.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use crate::gadget::{self, Mode, UpOpts};

pub const SOCKET: &str = "/run/deckjack-helper.sock";
pub const SOCKET_UNIT: &str = "/etc/systemd/system/deckjack-helper.socket";
pub const SERVICE_UNIT: &str = "/etc/systemd/system/deckjack-helper@.service";

pub fn socket_unit(user: &str) -> String {
    format!(
        "# Installed by deckjack.\n\
         [Unit]\n\
         Description=deckjack USB mode helper (socket)\n\
         \n\
         [Socket]\n\
         ListenStream={SOCKET}\n\
         SocketUser={user}\n\
         SocketMode=0600\n\
         Accept=yes\n\
         \n\
         [Install]\n\
         WantedBy=sockets.target\n"
    )
}

pub fn service_unit() -> String {
    format!(
        "# Installed by deckjack.\n\
         [Unit]\n\
         Description=deckjack USB mode helper\n\
         \n\
         [Service]\n\
         ExecStart={} helper serve\n\
         StandardInput=socket\n\
         StandardOutput=socket\n\
         StandardError=socket\n",
        gadget::INSTALLED_BIN
    )
}

fn systemctl(args: &[&str]) -> io::Result<()> {
    let ok = Command::new("systemctl").args(args).status()?.success();
    if ok {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "systemctl {} failed",
            args.join(" ")
        )))
    }
}

pub fn install_units(user: &str) -> io::Result<()> {
    fs::write(SERVICE_UNIT, service_unit())?;
    fs::write(SOCKET_UNIT, socket_unit(user))?;
    systemctl(&["daemon-reload"])?;
    // restart, so a changed SocketUser takes effect on reinstall
    systemctl(&["enable", "deckjack-helper.socket"])?;
    systemctl(&["restart", "deckjack-helper.socket"])
}

pub fn uninstall_units() {
    let _ = systemctl(&["disable", "--now", "deckjack-helper.socket"]);
    let _ = fs::remove_file(SOCKET_UNIT);
    let _ = fs::remove_file(SERVICE_UNIT);
    let _ = systemctl(&["daemon-reload"]);
}

fn code_for(e: &io::Error) -> i32 {
    if e.kind() == io::ErrorKind::NotFound {
        3
    } else {
        1
    }
}

/// Execute one helper command as root. Results go to stdout as KEY=value.
pub fn run_command(words: &[&str], uid: u32, gid: u32) -> i32 {
    match words {
        ["ping"] => 0,
        ["up", mode, opts @ ..] => {
            let Some(mode) = Mode::parse(mode) else {
                eprintln!("unknown mode {mode}");
                return 2;
            };
            let Some(opts) = UpOpts::parse(opts) else {
                eprintln!("unknown option");
                return 2;
            };
            match gadget::up(mode, opts, uid, gid) {
                Ok(r) => {
                    for (k, v) in [
                        ("HIDG", r.hidg),
                        ("FFS", r.ffs),
                        ("TOUCH", r.touch),
                        ("GUD", r.gud),
                    ] {
                        if let Some(p) = v {
                            println!("{k}={}", p.display());
                        }
                    }
                    if let Some(u) = r.udc {
                        println!("UDC={u}");
                    }
                    0
                }
                Err(e) => {
                    gadget::down();
                    eprintln!("{e}");
                    code_for(&e)
                }
            }
        }
        ["bind"] => match gadget::bind(uid, gid) {
            Ok(b) => {
                println!("UDC={}", b.udc);
                if let Some(h) = b.hidg {
                    println!("HIDG={}", h.display());
                }
                0
            }
            Err(e) => {
                eprintln!("{e}");
                code_for(&e)
            }
        },
        ["down"] => {
            gadget::down();
            0
        }
        _ => {
            eprintln!("unknown command");
            2
        }
    }
}

fn peer_cred(fd: i32) -> io::Result<libc::ucred> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred/len are valid for SO_PEERCRED.
    let r = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if r != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(cred)
    }
}

/// `deckjack helper serve`: handle one connection from systemd (fd 0/1/2).
pub fn serve() -> i32 {
    let code = serve_inner();
    println!("EXIT {code}");
    let _ = io::stdout().flush();
    code
}

fn serve_inner() -> i32 {
    let cred = match peer_cred(0) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("not a socket connection: {e}");
            return 2;
        }
    };
    // The socket file is mode 0600 and owned by the Deck user; check anyway.
    let owner = fs::metadata(SOCKET).map(|m| m.uid()).unwrap_or(0);
    if cred.uid != 0 && cred.uid != owner {
        eprintln!("uid {} may not use deckjack's helper", cred.uid);
        return 2;
    }
    // Don't wait forever on a silent client.
    let tv = libc::timeval {
        tv_sec: 5,
        tv_usec: 0,
    };
    // SAFETY: tv is a valid timeval for SO_RCVTIMEO.
    unsafe {
        libc::setsockopt(
            0,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    let mut buf = [0u8; 64];
    let mut n = 0;
    while n < buf.len() {
        match io::stdin().read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => {
                n += k;
                if buf[..n].contains(&b'\n') {
                    break;
                }
            }
            Err(e) => {
                eprintln!("reading command: {e}");
                return 2;
            }
        }
    }
    let line = String::from_utf8_lossy(&buf[..n]);
    let words: Vec<&str> = line.split_whitespace().collect();
    run_command(&words, cred.uid, cred.gid)
}

pub fn socket_present() -> bool {
    Path::new(SOCKET).exists()
}

#[cfg(test)]
mod tests {
    #[test]
    fn units_name_the_installed_binary_and_user() {
        let s = super::socket_unit("deck");
        assert!(
            s.contains("SocketUser=deck")
                && s.contains("SocketMode=0600")
                && s.contains("Accept=yes")
        );
        assert!(super::service_unit().contains("/home/.deckjack/bin/deckjack helper serve"));
    }
}
