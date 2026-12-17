//! "Is any app using the camera?" for control mode.
//!
//! Two sources, both event driven (no polling while idle):
//!  * PipeWire: links from the camera node to any node other than our own analysis stream
//!    (apps that use PipeWire cameras: browsers with the PipeWire camera backend, OBS, portals,
//!    most desktop apps on current distributions) — tracked in `control.rs` from registry events;
//!  * direct V4L2: other processes holding the device node open (apps that open /dev/videoN
//!    themselves) — inotify on the node wakes a scan of `/proc/*/fd`.
//!
//! [`UsageTracker`] debounces the combined signal: a short open (apps probing devices) does not
//! start anything, and a quick close/reopen (apps restarting the stream) does not stop it.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Processes that hold the camera on behalf of others; PipeWire usage is counted by links instead.
const SERVICE_PROCS: &[&str] = &["pipewire", "wireplumber"];

/// Debounces "camera in use".
#[derive(Clone, Debug)]
pub struct UsageTracker {
    on_delay: f64,
    off_delay: f64,
    raw: bool,
    changed_at: f64,
    active: bool,
}

impl UsageTracker {
    pub fn new(on_delay: f64, off_delay: f64) -> Self {
        Self { on_delay, off_delay, raw: false, changed_at: f64::NEG_INFINITY, active: false }
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// Latest raw observation.
    pub fn observe(&mut self, in_use: bool, t: f64) {
        if in_use != self.raw {
            self.raw = in_use;
            self.changed_at = t;
        }
    }

    /// Returns the new state when it flips.
    pub fn poll(&mut self, t: f64) -> Option<bool> {
        if self.raw == self.active {
            return None;
        }
        let delay = if self.raw { self.on_delay } else { self.off_delay };
        if t - self.changed_at >= delay {
            self.active = self.raw;
            Some(self.active)
        } else {
            None
        }
    }

    /// Seconds until [`UsageTracker::poll`] may flip the state (None: nothing pending).
    pub fn pending(&self, t: f64) -> Option<f64> {
        if self.raw == self.active {
            return None;
        }
        let delay = if self.raw { self.on_delay } else { self.off_delay };
        Some((self.changed_at + delay - t).max(0.0))
    }
}

/// Who holds the device node open, as far as `/proc` shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// Open file descriptors on the node, any process (us and the media services included).
    pub total: usize,
    /// Processes (pid, name) other than us and the media services.
    pub others: Vec<(u32, String)>,
}

/// Scans `/proc` for descriptors on `dev`. Processes whose `fd` directory we cannot read
/// (another user, or `PR_SET_DUMPABLE=0`) are invisible here; [`DirectUse`] covers them.
pub fn holders(proc_root: &Path, dev: &Path, own_pid: u32) -> Scan {
    let mut out = Scan::default();
    let Ok(dir) = std::fs::read_dir(proc_root) else { return out };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let Ok(fds) = std::fs::read_dir(e.path().join("fd")) else { continue };
        let n = fds.flatten().filter(|fd| std::fs::read_link(fd.path()).is_ok_and(|p| p == dev)).count();
        if n == 0 {
            continue;
        }
        out.total += n;
        if pid == own_pid {
            continue;
        }
        let comm = std::fs::read_to_string(e.path().join("comm")).unwrap_or_default().trim().to_owned();
        if !SERVICE_PROCS.contains(&comm.as_str()) {
            out.others.push((pid, comm));
        }
    }
    out
}

/// What one read of inotify events said.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Batch {
    pub opens: usize,
    pub closes: usize,
    /// The watch is gone (device unplugged / node removed): it must be added again.
    pub gone: bool,
    /// Events were lost: the open count can no longer be trusted.
    pub overflow: bool,
}

/// Parses a buffer of `struct inotify_event` records.
pub fn parse_events(buf: &[u8]) -> Batch {
    let mut b = Batch::default();
    let head = std::mem::size_of::<libc::inotify_event>();
    let mut off = 0;
    while off + head <= buf.len() {
        let u32_at = |o: usize| u32::from_ne_bytes(buf[off + o..off + o + 4].try_into().unwrap());
        let (mask, len) = (u32_at(4), u32_at(12) as usize);
        if mask & libc::IN_OPEN != 0 {
            b.opens += 1;
        }
        if mask & (libc::IN_CLOSE_WRITE | libc::IN_CLOSE_NOWRITE) != 0 {
            b.closes += 1;
        }
        if mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_UNMOUNT) != 0 {
            b.gone = true;
        }
        if mask & libc::IN_Q_OVERFLOW != 0 {
            b.overflow = true;
        }
        off += head + len;
    }
    b
}

/// Direct-V4L2 users, including ones `/proc` cannot show: inotify counts every open and close of
/// the node, so opens that no visible descriptor accounts for belong to hidden processes. They
/// count as users until their close arrives. The count never drops below what `/proc` shows and
/// is resynchronised after lost events or a replug, so it cannot stick forever.
#[derive(Clone, Debug, Default)]
pub struct DirectUse {
    outstanding: usize,
}

impl DirectUse {
    pub fn events(&mut self, b: &Batch) {
        self.outstanding = (self.outstanding + b.opens).saturating_sub(b.closes);
    }

    /// Start over from what `/proc` shows (start-up, lost events, device replugged).
    pub fn resync(&mut self, scan: &Scan) {
        self.outstanding = scan.total;
    }

    /// Users other than us and the media services.
    pub fn users(&mut self, scan: &Scan) -> usize {
        self.outstanding = self.outstanding.max(scan.total);
        scan.others.len() + (self.outstanding - scan.total)
    }
}

fn add_watch(fd: i32, dev: &Path) -> bool {
    let Ok(c) = CString::new(dev.as_os_str().as_bytes()) else { return false };
    let mask = libc::IN_OPEN | libc::IN_CLOSE_WRITE | libc::IN_CLOSE_NOWRITE | libc::IN_DELETE_SELF;
    // SAFETY: valid fd and C string.
    unsafe { libc::inotify_add_watch(fd, c.as_ptr(), mask) >= 0 }
}

/// Watches `dev` for opens and closes (inotify) on a background thread and calls `report` with the
/// number of other users: once at start, after every burst of events, and every `recheck_s` while
/// it is non-zero. If the node disappears (unplug), the watch is re-added when it is back.
pub fn watch_device(dev: PathBuf, recheck_s: u32, report: impl Fn(usize) + Send + 'static) -> io::Result<()> {
    // SAFETY: plain syscall; the fd is closed by the thread when it ends.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    if !add_watch(fd, &dev) {
        let e = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    let own = std::process::id();
    std::thread::Builder::new().name("facelight-usage".into()).spawn(move || {
        let mut buf = [0u8; 4096];
        let mut watching = true;
        let mut direct = DirectUse::default();
        let scan = holders(Path::new("/proc"), &dev, own);
        direct.resync(&scan);
        let mut last = direct.users(&scan);
        report(last);
        loop {
            let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let timeout = if !watching { 2000 } else if last > 0 { recheck_s as i32 * 1000 } else { -1 };
            // SAFETY: one valid pollfd.
            let r = unsafe { libc::poll(&mut p, 1, timeout) };
            if r < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
            let mut batch = Batch::default();
            if r > 0 {
                // Let a burst of opens/closes settle, then drain it.
                std::thread::sleep(std::time::Duration::from_millis(150));
                loop {
                    // SAFETY: reading into our buffer; the fd is non-blocking.
                    let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
                    if n <= 0 {
                        break;
                    }
                    let b = parse_events(&buf[..n as usize]);
                    batch.opens += b.opens;
                    batch.closes += b.closes;
                    batch.gone |= b.gone;
                    batch.overflow |= b.overflow;
                }
            }
            direct.events(&batch);
            if batch.gone {
                watching = false;
            }
            let mut resync = batch.overflow;
            if !watching && dev.exists() && add_watch(fd, &dev) {
                watching = true;
                resync = true;
            }
            let scan = holders(Path::new("/proc"), &dev, own);
            if resync || !watching {
                direct.resync(&scan);
            }
            let n = direct.users(&scan);
            if n != last || r > 0 {
                report(n);
            }
            last = n;
        }
        // SAFETY: our fd.
        unsafe { libc::close(fd) };
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_opens_do_not_start_and_quick_reopens_do_not_stop() {
        let mut u = UsageTracker::new(0.5, 1.5);
        u.observe(true, 0.0);
        u.observe(false, 0.2); // device probe
        assert_eq!(u.poll(1.0), None);
        assert!(!u.active());

        u.observe(true, 2.0);
        assert_eq!(u.poll(2.3), None);
        assert_eq!(u.pending(2.3).map(|p| (p * 10.0).round()), Some(2.0));
        assert_eq!(u.poll(2.5), Some(true));
        assert_eq!(u.poll(2.6), None);

        u.observe(false, 5.0); // app restarts its stream
        u.observe(true, 5.4);
        assert_eq!(u.poll(8.0), None);
        assert!(u.active());

        u.observe(false, 9.0);
        assert_eq!(u.poll(10.0), None);
        assert_eq!(u.poll(10.5), Some(false));
        assert_eq!(u.pending(11.0), None);
    }

    #[test]
    fn holders_scan_finds_other_processes_only() {
        let root = std::env::temp_dir().join(format!("facelight-proc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dev = root.join("video0");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&dev, b"").unwrap();
        let mk = |pid: u32, comm: &str, holds: bool| {
            let d = root.join(pid.to_string());
            std::fs::create_dir_all(d.join("fd")).unwrap();
            std::fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            let target = if holds { dev.clone() } else { root.join("other") };
            std::os::unix::fs::symlink(target, d.join("fd").join("3")).unwrap();
        };
        mk(10, "chrome", true);
        mk(11, "pipewire", true);
        mk(12, "bash", false);
        mk(13, "facelight", true); // ourselves
        let found = holders(&root, &dev, 13);
        assert_eq!(found.others, vec![(10, "chrome".to_owned())]);
        assert_eq!(found.total, 3);
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn event(mask: u32, name_len: u32) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&1i32.to_ne_bytes()); // wd
        v.extend_from_slice(&mask.to_ne_bytes());
        v.extend_from_slice(&0u32.to_ne_bytes()); // cookie
        v.extend_from_slice(&name_len.to_ne_bytes());
        v.extend(std::iter::repeat_n(0u8, name_len as usize));
        v
    }

    #[test]
    fn events_are_counted_and_a_lost_watch_is_noticed() {
        let mut buf = event(libc::IN_OPEN, 0);
        buf.extend(event(libc::IN_OPEN, 16));
        buf.extend(event(libc::IN_CLOSE_NOWRITE, 0));
        assert_eq!(parse_events(&buf), Batch { opens: 2, closes: 1, gone: false, overflow: false });
        // Unplug: the kernel drops the watch (IN_IGNORED) — it must be added again later.
        let b = parse_events(&event(libc::IN_IGNORED, 0));
        assert!(b.gone && b.opens == 0);
        assert!(parse_events(&event(libc::IN_Q_OVERFLOW, 0)).overflow);
    }

    #[test]
    fn hidden_opener_counts_until_its_close() {
        let none = Scan::default();
        let mut d = DirectUse::default();
        d.resync(&none);
        // A process with PR_SET_DUMPABLE=0 opens the camera: /proc shows nothing.
        d.events(&Batch { opens: 1, ..Default::default() });
        assert_eq!(d.users(&none), 1);
        // We open our control fd: visible in /proc, not a user.
        let ours = Scan { total: 1, others: vec![] };
        d.events(&Batch { opens: 1, ..Default::default() });
        assert_eq!(d.users(&ours), 1);
        // The hidden process closes: no users left, even with our fd still open.
        d.events(&Batch { closes: 1, ..Default::default() });
        assert_eq!(d.users(&ours), 0);
        // Closes without opens (fds inherited before we started) never go below what /proc shows.
        d.events(&Batch { closes: 5, ..Default::default() });
        assert_eq!(d.users(&ours), 0);
        // After lost events or a replug, start over from /proc: nothing can stick forever.
        d.events(&Batch { opens: 3, ..Default::default() });
        d.resync(&none);
        assert_eq!(d.users(&none), 0);
    }
}
