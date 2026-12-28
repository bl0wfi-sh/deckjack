//! Second screen: the GUD display and the touchscreen, as two FunctionFS
//! functions next to the controller.
//!
//! Threads, each blocking on one thing:
//!   gud ep0:    display requests (mode, on/off, SET_BUFFER)
//!   gud bulk:   pixel rectangles -> the shared framebuffer
//!   touch ep0:  HID requests for the touchscreen
//!   touch out:  queued touches -> interrupt IN endpoint
//! The status window (ui.rs) draws the framebuffer and queues touches.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::ffs::{self, Action, Ep0, Event};
use crate::gud::{self, Buffer, Effect};
use crate::helper::{Problem, problem};
use crate::touch::{self, Touch};

/// Pixels as 0x00RRGGBB; little-endian bytes are exactly X11's BGRX.
pub struct Frame {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u32>,
    /// Changed area since the window last drew: (x0, y0, x1, y1), exclusive.
    pub damage: Option<(usize, usize, usize, usize)>,
    pub seq: u64,
}

impl Frame {
    fn add_damage(&mut self, b: &Buffer) {
        let r = (
            b.x as usize,
            b.y as usize,
            (b.x + b.width) as usize,
            (b.y + b.height) as usize,
        );
        self.damage = Some(match self.damage {
            None => r,
            Some(d) => (d.0.min(r.0), d.1.min(r.1), d.2.max(r.2), d.3.max(r.3)),
        });
    }
}

/// Everything the USB threads and the window share.
pub struct Link {
    pub frame: Mutex<Frame>,
    frame_cv: Condvar,
    /// The PC configured the display function.
    pub gud_enabled: AtomicBool,
    /// The PC turned the display on (and hasn't turned it off).
    pub display_on: AtomicBool,
    /// At least one picture arrived since the display was turned on.
    pub has_frame: AtomicBool,
    pub touch_enabled: AtomicBool,
    touches: Mutex<VecDeque<Touch>>,
    touch_cv: Condvar,
    last_touch: Mutex<Touch>,
    pending: Mutex<Option<Buffer>>,
    pending_cv: Condvar,
    pub updates: AtomicU64,
    pub bytes: AtomicU64,
    stop: AtomicBool,
    /// Offer 32-bit colour (worth it on USB 3 only).
    deep_color: bool,
}

impl Link {
    pub fn new(deep_color: bool) -> Arc<Link> {
        let (w, h) = (gud::WIDTH as usize, gud::HEIGHT as usize);
        Arc::new(Link {
            frame: Mutex::new(Frame {
                w,
                h,
                px: vec![0; w * h],
                damage: None,
                seq: 0,
            }),
            frame_cv: Condvar::new(),
            gud_enabled: AtomicBool::new(false),
            display_on: AtomicBool::new(false),
            has_frame: AtomicBool::new(false),
            touch_enabled: AtomicBool::new(false),
            touches: Mutex::new(VecDeque::new()),
            touch_cv: Condvar::new(),
            last_touch: Mutex::new(Touch::default()),
            pending: Mutex::new(None),
            pending_cv: Condvar::new(),
            updates: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            deep_color,
        })
    }

    /// Is there a live picture to show?
    pub fn showing(&self) -> bool {
        self.display_on.load(Ordering::Relaxed) && self.has_frame.load(Ordering::Relaxed)
    }

    /// One line for the status screen.
    pub fn status_line(&self) -> String {
        if !self.gud_enabled.load(Ordering::Relaxed) {
            "Screen: waiting for the PC's display driver".into()
        } else if !self.display_on.load(Ordering::Relaxed) {
            "Screen: the PC sees the monitor; enable it in its display settings".into()
        } else {
            "Screen: waiting for the first picture".into()
        }
    }

    /// Wait up to `timeout` for a frame newer than `seq`.
    pub fn wait_frame(&self, seq: u64, timeout: Duration) {
        let f = self.frame.lock().unwrap();
        if f.seq == seq {
            let _ = self.frame_cv.wait_timeout(f, timeout);
        }
    }

    pub fn push_touch(&self, t: Touch) {
        if !self.touch_enabled.load(Ordering::Relaxed) {
            return;
        }
        let mut q = self.touches.lock().unwrap();
        // Drop stale moves if the PC isn't reading, but never a press/lift.
        if q.len() >= 64
            && let Some(i) = q.iter().position(|o| o.down && t.down)
        {
            q.remove(i);
        }
        q.push_back(t);
        self.touch_cv.notify_one();
    }

    pub(crate) fn pop_touch(&self) -> Option<Touch> {
        let mut q = self.touches.lock().unwrap();
        if q.is_empty() {
            q = self
                .touch_cv
                .wait_timeout(q, Duration::from_millis(100))
                .unwrap()
                .0;
        }
        q.pop_front()
    }

    fn set_display(&self, on: bool) {
        crate::log!("PC turned the screen {}", if on { "on" } else { "off" });
        self.display_on.store(on, Ordering::Relaxed);
        if !on {
            self.has_frame.store(false, Ordering::Relaxed);
        }
        self.frame_cv.notify_all();
    }

    fn wake_all(&self) {
        self.frame_cv.notify_all();
        self.touch_cv.notify_all();
        self.pending_cv.notify_all();
    }
}

// ---------------------------------------------------------------------------
// Touchscreen threads

fn touch_setup(ep0: &mut Ep0, s: ffs::Setup, link: &Link) {
    let intf = [touch::interface()];
    if s.request_type & 0x60 == 0x20 && s.request == ffs::GET_REPORT {
        match ((s.value >> 8) as u8, s.value as u8) {
            (ffs::REPORT_TYPE_FEATURE, touch::FEATURE_ID) => {
                return ep0.reply(&s, &touch::feature_report());
            }
            (ffs::REPORT_TYPE_INPUT, _) => {
                let t = *link.last_touch.lock().unwrap();
                return ep0.reply(&s, &t.encode());
            }
            _ => {}
        }
    }
    match ffs::route(&s, &intf, usize::MAX) {
        Action::Reply(d) => ep0.reply(&s, &d),
        Action::Ack => {
            ep0.read_data(&s);
        }
        _ => ep0.stall(&s),
    }
}

fn touch_writer(mut ep: File, link: Arc<Link>) {
    let mut last_err = None;
    while !link.stop.load(Ordering::Relaxed) {
        let Some(t) = link.pop_touch() else { continue };
        *link.last_touch.lock().unwrap() = t;
        if !link.touch_enabled.load(Ordering::Relaxed) {
            continue;
        }
        match ep.write(&t.encode()) {
            // A USB transfer is all-or-nothing; a short count can't happen.
            Ok(n) if n == touch::REPORT_LEN => last_err = None,
            Ok(_) => {}
            Err(e) => {
                if last_err != Some(e.kind()) {
                    crate::log!("touch write: {e}");
                    last_err = Some(e.kind());
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Display threads

fn gud_setup(ep0: &mut Ep0, s: ffs::Setup, dev: &mut gud::Device, link: &Link) {
    if s.request_type & 0x60 != 0x40 {
        return ep0.stall(&s); // only vendor requests
    }
    if s.is_in() {
        match dev.get(s.request, s.value) {
            Some(d) => ep0.reply(&s, &d),
            None => {
                crate::log!("screen: unsupported request 0x{:02x}", s.request);
                ep0.stall(&s);
            }
        }
        return;
    }
    let data = ep0.read_data(&s);
    match dev.set(s.request, &data) {
        Effect::None => {}
        Effect::Display(on) => link.set_display(on),
        Effect::Buffer(b) => {
            *link.pending.lock().unwrap() = Some(b);
            link.pending_cv.notify_one();
        }
    }
}

/// Read one bulk transfer of `len` bytes. Returns how much arrived; a short
/// packet ends a transfer early, which keeps us in step with the PC even
/// after it gives up on one.
fn read_transfer(ep: &mut File, buf: &mut Vec<u8>, len: usize) -> io::Result<usize> {
    // Chunks are a multiple of every max packet size, so only the PC's
    // final short packet can end a read early.
    const CHUNK: usize = 256 * 1024;
    buf.resize(len, 0);
    let mut got = 0;
    while got < len {
        let want = CHUNK.min(len - got);
        let n = ep.read(&mut buf[got..got + want])?;
        got += n;
        if n < want {
            break;
        }
    }
    Ok(got)
}

fn gud_bulk(mut ep: File, link: Arc<Link>) {
    let (mut wire, mut pixels) = (Vec::new(), Vec::new());
    let mut errors = 0u32;
    while !link.stop.load(Ordering::Relaxed) {
        let b = {
            let mut p = link.pending.lock().unwrap();
            if p.is_none() {
                p = link
                    .pending_cv
                    .wait_timeout(p, Duration::from_millis(100))
                    .unwrap()
                    .0;
            }
            p.take()
        };
        let Some(b) = b else { continue };
        let result = read_transfer(&mut ep, &mut wire, b.transfer as usize)
            .map_err(|e| e.to_string())
            .and_then(|n| {
                if n == b.transfer as usize {
                    Ok(())
                } else {
                    Err(format!("transfer ended at {n} of {} bytes", b.transfer))
                }
            })
            .and_then(|_| gud::unpack(&b, &wire, &mut pixels));
        if let Err(e) = result {
            errors += 1;
            if errors <= 5 || errors.is_power_of_two() {
                crate::log!("screen update dropped ({errors} so far): {e}");
            }
            if link.stop.load(Ordering::Relaxed) {
                break;
            }
            continue;
        }
        {
            let mut f = link.frame.lock().unwrap();
            let w = f.w;
            gud::blit(&mut f.px, w, &b, &pixels);
            f.add_damage(&b);
            f.seq += 1;
        }
        link.has_frame.store(true, Ordering::Relaxed);
        link.updates.fetch_add(1, Ordering::Relaxed);
        link.bytes.fetch_add(b.transfer as u64, Ordering::Relaxed);
        link.frame_cv.notify_all();
    }
}

// ---------------------------------------------------------------------------
// Session

pub struct Prepared {
    touch_ep0: Ep0,
    gud_ep0: Ep0,
    touch_dir: PathBuf,
    gud_dir: PathBuf,
}

fn fail(what: &str, e: io::Error) -> Problem {
    problem("Screen setup failed", &format!("{what}: {e}"))
}

/// Write both functions' descriptors. Must happen before the gadget binds.
pub fn prepare(touch_dir: &Path, gud_dir: &Path) -> Result<Prepared, Problem> {
    let touch_ep0 = ffs::open_function(touch_dir, &ffs::descriptors(&[touch::interface()]))
        .map_err(|e| fail("touchscreen descriptors", e))?;
    let gud_ep0 = ffs::open_function(gud_dir, &ffs::bulk_out_descriptors())
        .map_err(|e| fail("display descriptors", e))?;
    Ok(Prepared {
        touch_ep0,
        gud_ep0,
        touch_dir: touch_dir.into(),
        gud_dir: gud_dir.into(),
    })
}

pub struct Session {
    link: Arc<Link>,
    threads: Vec<JoinHandle<()>>,
}

/// After binding: open the endpoints and start serving.
pub fn start(p: Prepared, link: Arc<Link>) -> Result<Session, Problem> {
    let touch_ep = OpenOptions::new()
        .write(true)
        .open(p.touch_dir.join("ep1"))
        .map_err(|e| fail("touchscreen endpoint", e))?;
    let gud_ep = OpenOptions::new()
        .read(true)
        .open(p.gud_dir.join("ep1"))
        .map_err(|e| fail("display endpoint", e))?;
    let mut threads = Vec::new();
    threads.push(thread::spawn({
        let link = link.clone();
        let ep0 = p.touch_ep0;
        move || {
            ffs::serve_ep0(ep0, &link.stop, |ep0, ev| match ev {
                Event::Setup(s) => touch_setup(ep0, s, &link),
                Event::Enabled(on) => {
                    if on {
                        crate::log!("PC configured the touchscreen");
                    }
                    link.touch_enabled.store(on, Ordering::Relaxed);
                }
                Event::Other(e) => crate::log!("touchscreen usb event {e:?}"),
            })
        }
    }));
    threads.push(thread::spawn({
        let link = link.clone();
        move || touch_writer(touch_ep, link)
    }));
    threads.push(thread::spawn({
        let link = link.clone();
        let ep0 = p.gud_ep0;
        move || {
            let mut dev = gud::Device::new(link.deep_color);
            ffs::serve_ep0(ep0, &link.stop, |ep0, ev| match ev {
                Event::Setup(s) => gud_setup(ep0, s, &mut dev, &link),
                Event::Enabled(on) => {
                    if on {
                        crate::log!("PC configured the screen");
                    } else {
                        link.set_display(false);
                    }
                    link.gud_enabled.store(on, Ordering::Relaxed);
                }
                Event::Other(e) => crate::log!("screen usb event {e:?}"),
            })
        }
    }));
    threads.push(thread::spawn({
        let link = link.clone();
        move || gud_bulk(gud_ep, link)
    }));
    if std::env::var_os("DECKJACK_TOUCH_TEST").is_some() {
        threads.push(thread::spawn({
            let link = link.clone();
            move || touch_test(link)
        }));
    }
    Ok(Session { link, threads })
}

impl Session {
    /// Tell the threads to finish. Blocked transfers are released when the
    /// gadget unbinds, so call this before `helper::down_async`.
    pub fn stop(&self) {
        self.link.stop.store(true, Ordering::Relaxed);
        self.link.wake_all();
    }

    pub fn join(self) {
        for t in self.threads {
            let _ = t.join();
        }
        // Diagnostics: DECKJACK_SCREEN_DUMP=/path/to.png saves the last
        // picture the PC sent.
        if let Some(path) = std::env::var_os("DECKJACK_SCREEN_DUMP") {
            let f = self.link.frame.lock().unwrap();
            let mut c = crate::canvas::Canvas::new(f.w as i32, f.h as i32);
            c.px.copy_from_slice(&f.px);
            match std::fs::write(&path, c.to_png()) {
                Ok(()) => crate::log!("screen saved to {}", Path::new(&path).display()),
                Err(e) => crate::log!("screen dump: {e}"),
            }
        }
        crate::log!(
            "screen: {} updates, {} MB received",
            self.link.updates.load(Ordering::Relaxed),
            self.link.bytes.load(Ordering::Relaxed) / 1_000_000
        );
    }
}

/// Diagnostics: DECKJACK_TOUCH_TEST=1 taps the middle of the screen every
/// two seconds, to check the PC's touchscreen without using the window.
fn touch_test(link: Arc<Link>) {
    let (w, h) = (gud::WIDTH as i32, gud::HEIGHT as i32);
    while !link.stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_secs(2));
        link.push_touch(Touch::at(true, w / 2, h / 2, w, h));
        thread::sleep(Duration::from_millis(50));
        link.push_touch(Touch::at(false, w / 2, h / 2, w, h));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::FromRawFd;

    fn pair() -> (File, File) {
        let mut fds = [0; 2];
        // SAFETY: fds is a 2-element array for socketpair to fill.
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, fds.as_mut_ptr()) },
            0
        );
        // SAFETY: freshly created, owned descriptors.
        unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
    }

    fn setup(rt: u8, req: u8, value: u16, len: u16) -> Vec<u8> {
        let (v, l) = (value.to_le_bytes(), len.to_le_bytes());
        vec![rt, req, v[0], v[1], 0, 0, l[0], l[1], 4, 0, 0, 0]
    }

    /// Drive the display's ep0 and bulk threads the way the kernel driver
    /// does: mode set, display on, one LZ4 rectangle.
    #[test]
    fn display_flow() {
        let link = Link::new(false);
        let (ep0_ours, mut pc) = pair();
        let (bulk_ours, mut bulk_pc) = pair();
        let t0 = thread::spawn({
            let link = link.clone();
            move || {
                let mut dev = gud::Device::new(false);
                ffs::serve_ep0(Ep0 { file: ep0_ours }, &link.stop, |ep0, ev| {
                    if let Event::Setup(s) = ev {
                        gud_setup(ep0, s, &mut dev, &link)
                    }
                })
            }
        });
        let t1 = thread::spawn({
            let link = link.clone();
            move || gud_bulk(bulk_ours, link)
        });
        let mut buf = [0u8; 4096];
        let mut get = |pc: &mut File, req: u8, len: u16| -> Vec<u8> {
            pc.write_all(&setup(0xC1, req, 0, len)).unwrap();
            let n = pc.read(&mut buf).unwrap();
            buf[..n].to_vec()
        };
        let set = |pc: &mut File, req: u8, data: &[u8]| {
            pc.write_all(&setup(0x41, req, 0, data.len() as u16))
                .unwrap();
            if !data.is_empty() {
                pc.write_all(data).unwrap();
            }
        };

        assert_eq!(get(&mut pc, gud::req::GET_DESCRIPTOR, 30).len(), 30);
        assert_eq!(
            get(&mut pc, gud::req::GET_FORMATS, 32),
            [gud::FORMAT_RGB565]
        );
        let modes = get(&mut pc, gud::req::GET_CONNECTOR_MODES, 3072);
        let mut st = modes.clone();
        st.extend_from_slice(&[gud::FORMAT_RGB565, 0]);
        set(&mut pc, gud::req::SET_STATE_CHECK, &st);
        assert_eq!(get(&mut pc, gud::req::GET_STATUS, 1), [0]);
        set(&mut pc, gud::req::SET_STATE_COMMIT, &[]);
        set(&mut pc, gud::req::SET_DISPLAY_ENABLE, &[1]);
        assert_eq!(get(&mut pc, gud::req::GET_STATUS, 1), [0]);
        assert!(link.display_on.load(Ordering::Relaxed));

        // A 64x8 red rectangle at (100, 50), compressed.
        let raw: Vec<u8> = [0x00u8, 0xf8].repeat(64 * 8);
        let packed = lz4_flex::block::compress(&raw);
        let mut req = Vec::new();
        for v in [100u32, 50, 64, 8, raw.len() as u32] {
            req.extend_from_slice(&v.to_le_bytes());
        }
        req.push(1);
        req.extend_from_slice(&(packed.len() as u32).to_le_bytes());
        set(&mut pc, gud::req::SET_BUFFER, &req);
        assert_eq!(get(&mut pc, gud::req::GET_STATUS, 1), [0]);
        bulk_pc.write_all(&packed).unwrap();

        for _ in 0..100 {
            if link.showing() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(link.showing());
        {
            let f = link.frame.lock().unwrap();
            assert_eq!(f.px[50 * f.w + 100], 0xff0000);
            assert_eq!(f.px[57 * f.w + 163], 0xff0000);
            assert_eq!(f.px[58 * f.w + 163], 0);
            assert_eq!(f.damage, Some((100, 50, 164, 58)));
        }
        link.stop.store(true, Ordering::Relaxed);
        link.wake_all();
        t0.join().unwrap();
        drop(bulk_pc); // releases the bulk reader if it is waiting
        t1.join().unwrap();
    }
}
