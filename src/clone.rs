//! Clone mode: the PC sees the Deck's own controller (28de:1205).
//!
//! Three threads, each blocking on exactly one thing:
//!   reader:  Deck hidraw  -> latest 64-byte report
//!   writer:  latest report -> FunctionFS IN endpoint (the PC polls it at 1 kHz)
//!   control: FunctionFS ep0 <-> PC's control requests, relaying feature
//!            reports (serial, settings, haptics) to the real controller
//! The main thread only watches for exit and feeds the status screen.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::deck::{self, DeckUsb, REPORT_LEN};
use crate::ffs::{self, Action, EventType, Setup};
use crate::gadget::{self, Mode};
use crate::helper::{self, problem};
use crate::report::btn;
use crate::run::{EXIT_HOLD, set, wait_on_problem};
use crate::screen;
use crate::ui::{Phase, Shared};

type Report = [u8; REPORT_LEN];

#[derive(Default)]
struct Latest {
    report: Option<Report>,
    seq: u64,
}

struct Shared2 {
    latest: Mutex<Latest>,
    fresh: Condvar,
    /// Host has configured us (FunctionFS ENABLE .. DISABLE).
    enabled: AtomicBool,
    stop: AtomicBool,
}

// hidraw feature ioctls: _IOC(READ|WRITE, 'H', nr, len)
const fn hid_ioc(nr: u64, len: u64) -> u64 {
    (3 << 30) | (len << 16) | ((b'H' as u64) << 8) | nr
}
const FEATURE_BUF: usize = REPORT_LEN + 1; // report id 0 + 64 bytes

fn set_feature(fd: RawFd, data: &[u8]) -> io::Result<()> {
    let mut buf = [0u8; FEATURE_BUF];
    let n = data.len().min(REPORT_LEN);
    buf[1..1 + n].copy_from_slice(&data[..n]);
    // SAFETY: buf is FEATURE_BUF bytes, matching the size encoded in the ioctl.
    let r = unsafe { libc::ioctl(fd, hid_ioc(0x06, FEATURE_BUF as u64) as _, buf.as_mut_ptr()) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn get_feature(fd: RawFd) -> io::Result<Report> {
    let mut buf = [0u8; FEATURE_BUF];
    // SAFETY: as above.
    let r = unsafe { libc::ioctl(fd, hid_ioc(0x07, FEATURE_BUF as u64) as _, buf.as_mut_ptr()) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut out = [0u8; REPORT_LEN];
    out.copy_from_slice(&buf[1..]);
    Ok(out)
}

fn poll_in(fd: RawFd, ms: i32) -> bool {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut p, 1, ms) > 0 && p.revents & libc::POLLIN != 0 }
}

/// Read every queued report, keep the newest.
fn drain(hidraw: &mut File) -> io::Result<Option<Report>> {
    let mut newest = None;
    let mut buf = [0u8; REPORT_LEN];
    loop {
        match hidraw.read(&mut buf) {
            Ok(REPORT_LEN) => newest = Some(buf),
            Ok(_) => {} // short/odd report: ignore
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(newest),
            Err(e) => return Err(e),
        }
    }
}

fn reader(mut hidraw: File, sh: Arc<Shared2>) {
    let fd = hidraw.as_raw_fd();
    while !sh.stop.load(Ordering::Relaxed) {
        if !poll_in(fd, 100) {
            continue;
        }
        match drain(&mut hidraw) {
            Ok(Some(r)) => {
                let mut l = sh.latest.lock().unwrap();
                l.report = Some(r);
                l.seq += 1;
                sh.fresh.notify_all();
            }
            Ok(None) => {}
            Err(e) => {
                crate::log!("controller read failed: {e}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn writer(mut ep: File, sh: Arc<Shared2>) {
    let mut sent_seq = 0;
    let mut last_err: Option<io::ErrorKind> = None;
    while !sh.stop.load(Ordering::Relaxed) {
        let report = {
            let mut l = sh.latest.lock().unwrap();
            while l.seq == sent_seq && !sh.stop.load(Ordering::Relaxed) {
                l = sh
                    .fresh
                    .wait_timeout(l, Duration::from_millis(100))
                    .unwrap()
                    .0;
            }
            sent_seq = l.seq;
            l.report
        };
        let Some(report) = report else { continue };
        if !sh.enabled.load(Ordering::Relaxed) {
            continue;
        }
        // Blocks until the PC polls the endpoint (<= 1 ms while connected).
        match ep.write(&report) {
            // A USB transfer is all-or-nothing; a short count can't happen.
            Ok(n) if n == REPORT_LEN => last_err = None,
            Ok(_) => {}
            Err(e) => {
                if last_err != Some(e.kind()) {
                    crate::log!("endpoint write: {e}");
                    last_err = Some(e.kind());
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

struct Control {
    ep0: File,
    hidraw_fd: RawFd,
    intfs: Vec<deck::Interface>,
    ctrl_idx: usize,
    /// Reply for the next GET_REPORT after a command we didn't forward.
    fake: Option<Report>,
    seen: HashSet<u8>,
}

impl Control {
    fn reply(&mut self, data: &[u8], len: u16) {
        let n = data.len().min(len as usize);
        if let Err(e) = self.ep0.write(&data[..n]) {
            crate::log!("ep0 reply: {e}");
        }
    }

    fn read_data(&mut self, len: u16) -> Vec<u8> {
        let mut buf = vec![0u8; len as usize];
        match self.ep0.read(&mut buf) {
            Ok(n) => buf.truncate(n),
            Err(e) => {
                crate::log!("ep0 data: {e}");
                buf.clear();
            }
        }
        buf
    }

    fn stall(&mut self, s: &Setup) {
        // FunctionFS stalls a request when we do I/O in the wrong direction.
        let _ = if s.is_in() {
            self.ep0.read(&mut []).map(|_| ())
        } else {
            self.ep0.write(&[]).map(|_| ())
        };
    }

    fn handle(&mut self, s: Setup, sh: &Shared2) {
        match ffs::route(&s, &self.intfs, self.ctrl_idx) {
            Action::Reply(d) => self.reply(&d, s.length),
            Action::Ack => {
                let _ = self.read_data(s.length);
            }
            Action::GetInput => {
                let r = sh.latest.lock().unwrap().report.unwrap_or([0; REPORT_LEN]);
                self.reply(&r, s.length);
            }
            Action::GetFeature => {
                let r = match self.fake.take() {
                    Some(f) => f,
                    None => get_feature(self.hidraw_fd).unwrap_or_else(|e| {
                        crate::log!("get feature: {e}");
                        [0; REPORT_LEN]
                    }),
                };
                self.reply(&r, s.length);
            }
            Action::SetFeature => {
                let data = self.read_data(s.length);
                let Some(&cmd) = data.first() else { return };
                let allowed = deck::command_allowed(cmd);
                if self.seen.insert(cmd) {
                    crate::log!(
                        "PC command 0x{cmd:02x} {}",
                        if allowed {
                            "-> controller"
                        } else {
                            "(blocked, acknowledged only)"
                        }
                    );
                }
                if allowed {
                    self.fake = None;
                    if let Err(e) = set_feature(self.hidraw_fd, &data) {
                        crate::log!("set feature 0x{cmd:02x}: {e}");
                    }
                } else {
                    let mut f = [0u8; REPORT_LEN];
                    f[0] = cmd;
                    self.fake = Some(f);
                }
            }
            Action::Stall => {
                crate::log!("stall: {s:?}");
                self.stall(&s);
            }
        }
    }
}

fn control(mut c: Control, sh: Arc<Shared2>) {
    let fd = c.ep0.as_raw_fd();
    let mut buf = [0u8; ffs::EVENT_SIZE * 8];
    while !sh.stop.load(Ordering::Relaxed) {
        if !poll_in(fd, 100) {
            continue;
        }
        let n = match c.ep0.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                crate::log!("ep0 read: {e}");
                thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        for ev in buf[..n].chunks_exact(ffs::EVENT_SIZE) {
            match EventType::from(ev[8]) {
                EventType::Setup => c.handle(Setup::parse(&ev[..8]), &sh),
                EventType::Enable => {
                    crate::log!("PC configured the controller");
                    sh.enabled.store(true, Ordering::Relaxed);
                    sh.fresh.notify_all();
                }
                EventType::Disable | EventType::Unbind => {
                    sh.enabled.store(false, Ordering::Relaxed);
                }
                other => crate::log!("usb event {other:?}"),
            }
        }
    }
}

fn open_hidraw(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// For problem screens: is B held on the Deck right now?
fn b_from_hidraw(h: &mut Option<File>) -> bool {
    let Some(f) = h.as_mut() else { return false };
    static LAST: Mutex<bool> = Mutex::new(false);
    if let Ok(Some(r)) = drain(f)
        && let Some((s, _)) = deck::decode(&r)
    {
        *LAST.lock().unwrap() = s.pressed(btn::EAST);
    }
    *LAST.lock().unwrap()
}

struct Guard(bool);
impl Drop for Guard {
    fn drop(&mut self) {
        if self.0 {
            helper::down();
        }
    }
}

pub fn bridge(
    shared: &Shared,
    quit: &AtomicBool,
    opts: gadget::UpOpts,
    link: Option<Arc<screen::Link>>,
) -> i32 {
    // 1. The real controller.
    let Some(deck) = deck::find() else {
        wait_on_problem(
            shared,
            quit,
            || false,
            problem(
                "Steam Deck controller not found",
                "Clone mode copies the Deck's built-in controller, which wasn't found on the USB bus.\n\
                 Choose Generic in the menu instead, or run `deckjack doctor` in Desktop Mode.",
            ),
        );
        return 2;
    };
    let Some(ctrl_idx) = deck
        .interfaces
        .iter()
        .position(|i| i.number == deck::CONTROLLER_INTERFACE)
    else {
        wait_on_problem(
            shared,
            quit,
            || false,
            problem(
                "Unexpected controller layout",
                "No vendor interface (2) found.",
            ),
        );
        return 2;
    };
    let hidraw_path = deck.interfaces[ctrl_idx].hidraw.clone();
    let hidraw = match hidraw_path.as_deref().map(open_hidraw) {
        Some(Ok(f)) => f,
        other => {
            let why = match other {
                Some(Err(e)) => format!("{}: {e}", hidraw_path.unwrap().display()),
                _ => "no hidraw device for the controller interface".into(),
            };
            wait_on_problem(
                shared,
                quit,
                || false,
                problem(
                    "Can't read the Deck's controller",
                    &format!("{why}\nRun `deckjack doctor` in Desktop Mode."),
                ),
            );
            return 2;
        }
    };
    crate::log!(
        "controller: {} ({})",
        deck.sysfs.display(),
        hidraw_path.as_ref().unwrap().display()
    );
    set(shared, |s| {
        s.source = Some(format!("{} (raw passthrough)", deck.product))
    });

    // 2. Gadget, FunctionFS descriptors, bind.
    let mut probe = Some(hidraw.try_clone().expect("dup hidraw"));
    let up = match helper::up(Mode::Clone, opts) {
        Ok(up) => up,
        Err(p) => {
            wait_on_problem(shared, quit, || b_from_hidraw(&mut probe), p);
            return 1;
        }
    };
    let ffs_dir = up.ffs.expect("checked by helper::up");
    let mut guard = Guard(true);
    // Second screen: its functions need descriptors before the bind below.
    let prepared = match (&up.touch, &up.gud) {
        (Some(t), Some(g)) => match screen::prepare(t, g) {
            Ok(p) => Some(p),
            Err(p) => {
                wait_on_problem(shared, quit, || b_from_hidraw(&mut probe), p);
                return 1;
            }
        },
        _ => None,
    };
    let (ep0, udc, ep) = match setup_function(&deck, ctrl_idx, &ffs_dir) {
        Ok(v) => v,
        Err(p) => {
            wait_on_problem(shared, quit, || b_from_hidraw(&mut probe), p);
            return 1;
        }
    };
    let session = match (prepared, link) {
        (Some(p), Some(link)) => match screen::start(p, link) {
            Ok(s) => Some(s),
            Err(p) => {
                wait_on_problem(shared, quit, || b_from_hidraw(&mut probe), p);
                return 1;
            }
        },
        _ => None,
    };
    drop(probe);
    crate::log!("clone up on {udc}");

    // 3. Threads.
    let sh = Arc::new(Shared2 {
        latest: Mutex::new(Latest::default()),
        fresh: Condvar::new(),
        enabled: AtomicBool::new(false),
        stop: AtomicBool::new(false),
    });
    let ctl = Control {
        hidraw_fd: hidraw.as_raw_fd(),
        ep0,
        intfs: deck.interfaces.clone(),
        ctrl_idx,
        fake: None,
        seen: HashSet::new(),
    };
    let reader_h = hidraw.try_clone().expect("dup hidraw");
    let threads = [
        thread::spawn({
            let sh = sh.clone();
            move || reader(reader_h, sh)
        }),
        thread::spawn({
            let sh = sh.clone();
            move || writer(ep, sh)
        }),
        thread::spawn({
            let sh = sh.clone();
            move || control(ctl, sh)
        }),
    ];

    // 4. Watch for exit; feed the status screen.
    monitor(&udc, shared, quit, &sh);

    // 5. Teardown: unbinding releases any blocked endpoint write, then the
    // helper waits for our files to close before removing the function.
    set(shared, |s| s.phase = Phase::Stopping);
    sh.stop.store(true, Ordering::Relaxed);
    sh.fresh.notify_all();
    guard.0 = false;
    if let Some(s) = &session {
        s.stop();
    }
    let pending = helper::down_async();
    for t in threads {
        let _ = t.join();
    }
    if let Some(s) = session {
        s.join();
    }
    drop(hidraw);
    pending.wait();
    crate::log!("teardown complete");
    0
}

fn setup_function(
    deck: &DeckUsb,
    ctrl_idx: usize,
    dir: &Path,
) -> Result<(File, String, File), helper::Problem> {
    let fail = |what: &str, e: io::Error| problem("USB setup failed", &format!("{what}: {e}"));
    let mut ep0 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join("ep0"))
        .map_err(|e| fail("open ep0", e))?;
    for i in &deck.interfaces {
        crate::log!(
            "cloning interface {}: class {}/{}/{}, report desc {} bytes, ep max {} interval {} ms",
            i.number,
            i.class,
            i.subclass,
            i.protocol,
            i.report_desc.len(),
            i.max_packet,
            i.interval_ms
        );
    }
    let blob = ffs::descriptors(&deck.interfaces);
    if let Err(e) = ep0.write_all(&blob) {
        let hex: String = blob.iter().map(|b| format!("{b:02x}")).collect();
        crate::log!("rejected descriptor blob: {hex}");
        return Err(fail("USB descriptors", e));
    }
    ep0.write_all(&ffs::strings())
        .map_err(|e| fail("USB strings", e))?;
    let udc = helper::bind()?.udc;
    let ep = OpenOptions::new()
        .write(true)
        .open(dir.join(format!("ep{}", ctrl_idx + 1)))
        .map_err(|e| fail("open endpoint", e))?;
    Ok((ep0, udc, ep))
}

fn monitor(udc: &str, shared: &Shared, quit: &AtomicBool, sh: &Shared2) {
    let mut hold_start: Option<Instant> = None;
    let mut usb_state = String::new();
    let mut next_usb = Instant::now();
    let mut last_seq = 0;
    let mut frames: u64 = 0;
    while !quit.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(16));
        let now = Instant::now();
        let (report, seq) = {
            let l = sh.latest.lock().unwrap();
            (l.report, l.seq)
        };
        frames += seq - last_seq;
        last_seq = seq;
        if now >= next_usb {
            next_usb = now + Duration::from_millis(250);
            let st = gadget::udc_state(udc).unwrap_or_else(|| "unknown".into());
            if st != usb_state {
                crate::log!("usb: {st}");
                usb_state = st;
            }
        }
        let decoded = report.as_ref().and_then(|r| deck::decode(r));
        let combo = decoded
            .map(|(s, _)| s.pressed(btn::SELECT) && s.pressed(btn::START))
            .unwrap_or(false);
        let hold = if combo {
            let t = *hold_start.get_or_insert(now);
            (now - t).as_secs_f32() / EXIT_HOLD.as_secs_f32()
        } else {
            hold_start = None;
            0.0
        };
        if hold >= 1.0 {
            crate::log!("exit combo held");
            break;
        }
        let connected = usb_state == "configured" && sh.enabled.load(Ordering::Relaxed);
        set(shared, |u| {
            if let Some((s, x)) = decoded {
                u.pad = s;
                u.extras = Some(x);
            }
            u.exit_hold = hold.min(1.0);
            u.reports = frames;
            u.usb_state = usb_state.clone();
            u.phase = if connected {
                Phase::Connected
            } else {
                Phase::WaitingForPc
            };
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ioctl_numbers_match_linux_headers() {
        // HIDIOCSFEATURE(65) / HIDIOCGFEATURE(65) as computed by <linux/hidraw.h>
        assert_eq!(super::hid_ioc(0x06, 65), 0xC041_4806);
        assert_eq!(super::hid_ioc(0x07, 65), 0xC041_4807);
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;
    use std::os::fd::FromRawFd;

    fn event(kind: u8, setup: [u8; 8]) -> Vec<u8> {
        let mut e = setup.to_vec();
        e.extend_from_slice(&[kind, 0, 0, 0]);
        e
    }

    fn setup(rt: u8, req: u8, value: u16, index: u16, len: u16) -> [u8; 8] {
        let (v, i, l) = (value.to_le_bytes(), index.to_le_bytes(), len.to_le_bytes());
        [rt, req, v[0], v[1], i[0], i[1], l[0], l[1]]
    }

    /// Drive the ep0 thread through a SEQPACKET socket pair, which keeps
    /// message boundaries like FunctionFS's ep0 does.
    #[test]
    fn control_requests() {
        let mut fds = [0; 2];
        // SAFETY: fds is a 2-element array for socketpair to fill.
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, fds.as_mut_ptr()) },
            0
        );
        // SAFETY: freshly created, owned descriptors.
        let (ours, mut pc) = unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
        let id = deck::default_identity();
        let sh = Arc::new(Shared2 {
            latest: Mutex::new(Latest {
                report: Some([7; REPORT_LEN]),
                seq: 1,
            }),
            fresh: Condvar::new(),
            enabled: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        });
        let ctl = Control {
            ep0: ours,
            hidraw_fd: -1,
            intfs: id.interfaces.clone(),
            ctrl_idx: 2,
            fake: None,
            seen: HashSet::new(),
        };
        let t = thread::spawn({
            let sh = sh.clone();
            move || control(ctl, sh)
        });
        let mut buf = [0u8; 512];
        let mut ask = |pc: &mut File, ev: Vec<u8>, data: Option<&[u8]>| -> Vec<u8> {
            pc.write_all(&ev).unwrap();
            if let Some(d) = data {
                pc.write_all(d).unwrap();
            }
            let n = pc.read(&mut buf).unwrap();
            buf[..n].to_vec()
        };

        // Host enumerates: report descriptor of the vendor interface.
        let r = ask(&mut pc, event(4, setup(0x81, 6, 0x2200, 2, 255)), None);
        assert_eq!(r, deck::fallback::VENDOR);

        // Host configures us.
        pc.write_all(&event(2, [0; 8])).unwrap();
        thread::sleep(Duration::from_millis(150));
        assert!(sh.enabled.load(Ordering::Relaxed));

        // GET_REPORT(input) returns the latest controller report.
        let r = ask(
            &mut pc,
            event(4, setup(0xA1, ffs::GET_REPORT, 0x0100, 2, 64)),
            None,
        );
        assert_eq!(r, [7; REPORT_LEN]);

        // A blocked command (factory reset) is acknowledged, never forwarded,
        // and the following GET_REPORT(feature) gets a harmless echo.
        let mut cmd = [0u8; REPORT_LEN];
        cmd[0] = 0x86;
        pc.write_all(&event(4, setup(0x21, ffs::SET_REPORT, 0x0300, 2, 64)))
            .unwrap();
        pc.write_all(&cmd).unwrap();
        thread::sleep(Duration::from_millis(50));
        let r = ask(
            &mut pc,
            event(4, setup(0xA1, ffs::GET_REPORT, 0x0300, 2, 64)),
            None,
        );
        assert_eq!(r[0], 0x86);
        assert!(r[1..].iter().all(|b| *b == 0));

        // SET_IDLE on the mouse interface: zero-length status stage.
        pc.write_all(&event(4, setup(0x21, ffs::SET_IDLE, 0, 0, 0)))
            .unwrap();
        // GET_PROTOCOL on the keyboard interface: report protocol.
        let r = ask(
            &mut pc,
            event(4, setup(0xA1, ffs::GET_PROTOCOL, 0, 1, 1)),
            None,
        );
        assert_eq!(r, [1]);

        sh.stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
    }
}
