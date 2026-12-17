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

/// Processes (pid, name) other than us and the media services that hold `dev` open.
pub fn holders(proc_root: &Path, dev: &Path, own_pid: u32) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir(proc_root) else { return out };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        if pid == own_pid {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(e.path().join("fd")) else { continue }; // not ours to read
        let holds = fds.flatten().any(|fd| std::fs::read_link(fd.path()).is_ok_and(|p| p == dev));
        if !holds {
            continue;
        }
        let comm = std::fs::read_to_string(e.path().join("comm")).unwrap_or_default().trim().to_owned();
        if SERVICE_PROCS.contains(&comm.as_str()) {
            continue;
        }
        out.push((pid, comm));
    }
    out
}

/// Watches `dev` for opens and closes (inotify) on a background thread and calls `report` with the
/// number of other processes holding it: once at start, after every burst of events, and every
/// `recheck_s` while it is non-zero (a missed close must not keep the camera tuned forever).
pub fn watch_device(dev: PathBuf, recheck_s: u32, report: impl Fn(usize) + Send + 'static) -> io::Result<()> {
    // SAFETY: plain syscalls; the fd is closed by the thread when it ends.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let c = CString::new(dev.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let mask = libc::IN_OPEN | libc::IN_CLOSE_WRITE | libc::IN_CLOSE_NOWRITE;
    // SAFETY: valid fd and C string.
    if unsafe { libc::inotify_add_watch(fd, c.as_ptr(), mask) } < 0 {
        let e = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    let own = std::process::id();
    std::thread::Builder::new().name("facelight-usage".into()).spawn(move || {
        let mut buf = [0u8; 4096];
        let mut last = holders(Path::new("/proc"), &dev, own).len();
        report(last);
        loop {
            let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let timeout = if last > 0 { recheck_s as i32 * 1000 } else { -1 };
            // SAFETY: one valid pollfd.
            let r = unsafe { libc::poll(&mut p, 1, timeout) };
            if r < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
            if r > 0 {
                // Let a burst of opens/closes settle, then drain it.
                std::thread::sleep(std::time::Duration::from_millis(150));
                loop {
                    // SAFETY: reading into our buffer; non-blocking check via poll below.
                    let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
                    if n <= 0 {
                        break;
                    }
                    let mut q = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                    // SAFETY: one valid pollfd, zero timeout.
                    if unsafe { libc::poll(&mut q, 1, 0) } <= 0 {
                        break;
                    }
                }
            }
            let n = holders(Path::new("/proc"), &dev, own).len();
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
        assert_eq!(found, vec![(10, "chrome".to_owned())]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
