//! Output to a v4l2loopback device ("Facelight Camera") for apps that only speak V4L2.
//!
//! On-demand: v4l2loopback ≥ 0.15 (checked at start) sends `V4L2_EVENT_PRI_CLIENT_USAGE` to the producer whenever a
//! reader starts or stops streaming (count 1/0). A watcher thread sleeps in `poll(POLLPRI)` and
//! reports changes; the main loop opens the real camera only while the count is non-zero.
//! With `exclusive_caps=1` the device advertises CAPTURE only while a producer streams, so we
//! write one placeholder frame at start-up and keep the descriptor open (cheap: no further writes
//! while nobody watches). See docs/DESIGN.md.

use crate::v4l2sys::{self as sys};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;

// ------------------------------------------------------------------------ pixel packing

/// Packs planar I420 (4:2:0) into YUYV (4:2:2): each chroma row serves two luma rows.
/// `w` and `h` must be even; `out` is `w*h*2` bytes.
pub fn i420_to_yuyv(y: &[u8], u: &[u8], v: &[u8], w: usize, h: usize, out: &mut [u8]) {
    assert!(w.is_multiple_of(2) && h.is_multiple_of(2), "odd size {w}x{h}");
    assert!(y.len() >= w * h && u.len() >= w * h / 4 && v.len() >= w * h / 4 && out.len() >= w * h * 2);
    let cw = w / 2;
    for row in 0..h {
        let yr = &y[row * w..row * w + w];
        let cr = (row / 2) * cw;
        let (ur, vr) = (&u[cr..cr + cw], &v[cr..cr + cw]);
        let dst = &mut out[row * w * 2..row * w * 2 + w * 2];
        for (i, d) in dst.chunks_exact_mut(4).enumerate() {
            d[0] = yr[2 * i];
            d[1] = ur[i];
            d[2] = yr[2 * i + 1];
            d[3] = vr[i];
        }
    }
}

/// BT.601 limited-range Y, Cb, Cr of one full-range RGB pixel.
fn ycbcr(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let y = 16.0 + (65.481 * r + 128.553 * g + 24.966 * b) / 255.0;
    let cb = 128.0 + (-37.797 * r - 74.203 * g + 112.0 * b) / 255.0;
    let cr = 128.0 + (112.0 * r - 93.786 * g - 18.214 * b) / 255.0;
    (y, cb, cr)
}

/// Packs 4-byte pixels (R,G,B,x if `rgb_order`, else B,G,R,x) into BT.601 limited-range YUYV,
/// averaging chroma over each horizontal pair. Used for the placeholder frame and tests; the
/// video path goes through I420.
pub fn rgba_to_yuyv(px: &[u8], w: usize, h: usize, rgb_order: bool, out: &mut [u8]) {
    assert!(w.is_multiple_of(2), "odd width {w}");
    assert!(px.len() >= w * h * 4 && out.len() >= w * h * 2);
    let rgb = |p: &[u8]| {
        let (r, g, b) = if rgb_order { (p[0], p[1], p[2]) } else { (p[2], p[1], p[0]) };
        ycbcr(r as f32, g as f32, b as f32)
    };
    for (src, dst) in px[..w * h * 4].chunks_exact(8).zip(out.chunks_exact_mut(4)) {
        let (y0, cb0, cr0) = rgb(&src[0..4]);
        let (y1, cb1, cr1) = rgb(&src[4..8]);
        let q = |v: f32| v.round().clamp(0.0, 255.0) as u8;
        dst[0] = q(y0);
        dst[1] = q((cb0 + cb1) / 2.0);
        dst[2] = q(y1);
        dst[3] = q((cr0 + cr1) / 2.0);
    }
}

/// A calm dark-grey frame shown while the real camera starts (or if it disappears).
pub fn placeholder_frame(w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0; w * h * 2];
    for p in out.chunks_exact_mut(4) {
        p.copy_from_slice(&[32, 128, 32, 128]);
    }
    out
}

// ------------------------------------------------------------------------ device

/// Finds the loopback device whose card label is `label` (sysfs `name`). Opens nothing.
pub fn find_loopback(sysfs: &Path, label: &str) -> Option<PathBuf> {
    let mut found: Vec<(u32, PathBuf)> = std::fs::read_dir(sysfs)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let n = name.strip_prefix("video")?.parse::<u32>().ok()?;
            let card = std::fs::read_to_string(e.path().join("name")).ok()?;
            (card.trim() == label).then(|| (n, PathBuf::from(format!("/dev/{name}"))))
        })
        .collect();
    found.sort();
    found.into_iter().next().map(|f| f.1)
}

pub struct LoopbackSink {
    fd: Arc<OwnedFd>,
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub card: String,
}

impl LoopbackSink {
    /// Opens a v4l2loopback device as the producer and sets YUYV `w`×`h` @ `fps`.
    /// Refuses anything that is not a v4l2loopback device (never writes into a real camera).
    pub fn open(path: &Path, w: u32, h: u32, fps: u32) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let fd: OwnedFd = f.into();
        let cap = sys::query_cap(&fd)?;
        if cap.driver != "v4l2 loopback" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is \"{}\" ({}), not a v4l2loopback device", path.display(), cap.card, cap.driver),
            ));
        }
        if cap.caps & sys::V4L2_CAP_VIDEO_OUTPUT == 0 {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                format!("{} already has a producer (is facelight running twice?)", path.display()),
            ));
        }

        let mut fmt: sys::v4l2_format = sys::zeroed();
        fmt.type_ = sys::V4L2_BUF_TYPE_VIDEO_OUTPUT;
        fmt.fmt.pix = sys::v4l2_pix_format {
            width: w,
            height: h,
            pixelformat: sys::V4L2_PIX_FMT_YUYV,
            field: sys::V4L2_FIELD_NONE,
            bytesperline: w * 2,
            sizeimage: w * h * 2,
            colorspace: sys::V4L2_COLORSPACE_SMPTE170M,
            ycbcr_enc: sys::V4L2_YCBCR_ENC_601,
            quantization: sys::V4L2_QUANTIZATION_LIM_RANGE,
            xfer_func: sys::V4L2_XFER_FUNC_709,
            ..Default::default()
        };
        // SAFETY: fmt is a v4l2_format.
        unsafe { sys::ioctl(fd.as_raw_fd(), sys::VIDIOC_S_FMT, &mut fmt)? };
        // SAFETY: the kernel filled in `pix` for an output format.
        let got = unsafe { fmt.fmt.pix };
        if got.width != w || got.height != h || got.pixelformat != sys::V4L2_PIX_FMT_YUYV {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} refused YUYV {w}x{h} (got {}x{}); is the module loaded with other limits or keep_format?",
                    path.display(),
                    got.width,
                    got.height
                ),
            ));
        }

        let mut parm: sys::v4l2_streamparm = sys::zeroed();
        parm.type_ = sys::V4L2_BUF_TYPE_VIDEO_OUTPUT;
        parm.parm.output = sys::v4l2_outputparm {
            timeperframe: sys::v4l2_fract { numerator: 1, denominator: fps.max(1) },
            ..Default::default()
        };
        // SAFETY: parm is a v4l2_streamparm. Best effort: only advertised to readers.
        if let Err(e) = unsafe { sys::ioctl(fd.as_raw_fd(), sys::VIDIOC_S_PARM, &mut parm) } {
            eprintln!("facelight: {}: could not set {fps} fps ({e}); continuing", path.display());
        }
        Ok(Self { fd: Arc::new(fd), path: path.to_owned(), width: w, height: h, card: cap.card })
    }

    pub fn frame_len(&self) -> usize {
        self.width as usize * self.height as usize * 2
    }

    /// Writes one YUYV frame (one `write()`: v4l2loopback copies it into its ring buffer).
    pub fn write_frame(&self, frame: &[u8]) -> io::Result<()> {
        let n = self.frame_len();
        if frame.len() < n {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "short frame"));
        }
        loop {
            // SAFETY: frame is valid for n bytes.
            let r = unsafe { libc::write(self.fd.as_raw_fd(), frame.as_ptr().cast(), n) };
            if r >= 0 {
                return if r as usize == n { Ok(()) } else { Err(io::Error::from(io::ErrorKind::WriteZero)) };
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    /// Subscribes to the client-usage event and starts a thread that calls `on_event` with the
    /// number of streaming readers (the initial value comes first), or `Err` if the device fails.
    ///
    /// The event alone is not trusted: in v0.15.4 the initial value of a subscription is computed
    /// before it is queued, so a concurrent STREAMOFF can be overtaken by a stale "1". The thread
    /// therefore re-reads the real state (re-subscribe with SEND_INITIAL: two ioctls) 0.5 s after
    /// every event and every 3 s otherwise. Repeated values are expected; see [`usage_change`].
    pub fn watch_usage<F>(&self, on_event: F) -> io::Result<UsageWatcher>
    where
        F: Fn(io::Result<u32>) + Send + 'static,
    {
        subscribe_usage(self.fd.as_raw_fd())?;

        let mut p = [0i32; 2];
        // SAFETY: p has room for two fds.
        if unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pipe2 returned two fresh descriptors we now own.
        let (stop_r, stop_w) = unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) };
        let fd = self.fd.clone();
        let thread = std::thread::Builder::new().name("facelight-usage".into()).spawn(move || {
            let raw = fd.as_raw_fd();
            let mut fds = [
                libc::pollfd { fd: raw, events: libc::POLLPRI, revents: 0 },
                libc::pollfd { fd: stop_r.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            let mut timeout = RESYNC_AFTER_EVENT_MS;
            loop {
                fds[0].revents = 0;
                fds[1].revents = 0;
                // SAFETY: fds is a valid array of two pollfds.
                let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
                if r < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    on_event(Err(e));
                    return;
                }
                if fds[1].revents != 0 {
                    return; // asked to stop
                }
                if r == 0 {
                    // Periodic re-check of the real reader count.
                    match resubscribe_usage(raw) {
                        Ok(()) => {
                            if let Some(n) = drain_usage(raw) {
                                on_event(Ok(n));
                            }
                        }
                        Err(e) => {
                            on_event(Err(e));
                            return;
                        }
                    }
                    timeout = RESYNC_PERIOD_MS;
                    continue;
                }
                if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    on_event(Err(io::Error::new(io::ErrorKind::BrokenPipe, "loopback device went away")));
                    return;
                }
                if let Some(n) = drain_usage(raw) {
                    on_event(Ok(n));
                }
                timeout = RESYNC_AFTER_EVENT_MS;
            }
        })?;
        Ok(UsageWatcher { stop: Some(stop_w), thread: Some(thread) })
    }
}

const RESYNC_AFTER_EVENT_MS: i32 = 500;
const RESYNC_PERIOD_MS: i32 = 3000;

fn usage_subscription() -> sys::v4l2_event_subscription {
    sys::v4l2_event_subscription {
        type_: sys::V4L2_EVENT_PRI_CLIENT_USAGE,
        flags: sys::V4L2_EVENT_SUB_FL_SEND_INITIAL,
        ..Default::default()
    }
}

fn subscribe_usage(fd: i32) -> io::Result<()> {
    let mut sub = usage_subscription();
    // SAFETY: sub is a v4l2_event_subscription.
    unsafe { sys::ioctl(fd, sys::VIDIOC_SUBSCRIBE_EVENT, &mut sub) }
}

/// Unsubscribe + subscribe: the kernel queues a fresh initial value computed now.
fn resubscribe_usage(fd: i32) -> io::Result<()> {
    let mut sub = usage_subscription();
    // SAFETY: sub is a v4l2_event_subscription.
    unsafe { sys::ioctl(fd, sys::VIDIOC_UNSUBSCRIBE_EVENT, &mut sub)? };
    subscribe_usage(fd)
}

/// Dequeues all pending events (the fd is non-blocking); returns the newest reader count.
fn drain_usage(fd: i32) -> Option<u32> {
    let mut last = None;
    loop {
        let mut ev: sys::v4l2_event = sys::zeroed();
        // SAFETY: ev is a v4l2_event; the fd is non-blocking.
        match unsafe { sys::ioctl(fd, sys::VIDIOC_DQEVENT, &mut ev) } {
            Ok(()) if ev.type_ == sys::V4L2_EVENT_PRI_CLIENT_USAGE => last = Some(ev.u[0] as u32),
            Ok(()) => {}
            Err(_) => return last, // ENOENT: queue empty
        }
    }
}

/// New "someone is watching" state if `n` readers changes it, else `None` (repeated re-checks
/// must not re-arm timers, or the idle timer would never fire).
pub fn usage_change(watching: bool, n: u32) -> Option<bool> {
    let now = n > 0;
    (now != watching).then_some(now)
}

/// Lowest v4l2loopback version whose CLIENT_USAGE event covers `read()` readers too
/// (0.13.x does not send it for `read()`).
pub const MIN_MODULE_VERSION: (u32, u32) = (0, 15);

/// Parses "0.15.4" (or "0.15") into (major, minor).
pub fn parse_module_version(s: &str) -> Option<(u32, u32)> {
    let mut it = s.trim().split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().ok()?;
    Some((major, minor))
}

/// Checks `/sys/module/v4l2loopback/version`. Unknown version (no file) passes with `Ok(None)`.
pub fn check_module_version(path: &Path) -> Result<Option<String>, String> {
    let Ok(text) = std::fs::read_to_string(path) else { return Ok(None) };
    let v = text.trim().to_owned();
    match parse_module_version(&v) {
        Some(got) if got >= MIN_MODULE_VERSION => Ok(Some(v)),
        Some(_) => Err(format!(
            "v4l2loopback {v} is too old: facelight needs {}.{} or newer to open the camera on demand",
            MIN_MODULE_VERSION.0, MIN_MODULE_VERSION.1
        )),
        None => Err(format!("cannot parse v4l2loopback version \"{v}\" ({})", path.display())),
    }
}

/// Stops its thread on drop.
pub struct UsageWatcher {
    stop: Option<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for UsageWatcher {
    fn drop(&mut self) {
        if let Some(w) = self.stop.take() {
            // SAFETY: one byte from a valid buffer into our pipe.
            unsafe { libc::write(w.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn i420_packs_into_yuyv() {
        // 4x2: luma 0..7, one chroma row of two samples.
        let y: Vec<u8> = (0..8).collect();
        let (u, v) = ([100, 101], [200, 201]);
        let mut out = [0u8; 16];
        i420_to_yuyv(&y, &u, &v, 4, 2, &mut out);
        assert_eq!(out, [0, 100, 1, 200, 2, 101, 3, 201, 4, 100, 5, 200, 6, 101, 7, 201]);
    }

    #[test]
    fn i420_uses_the_right_chroma_row() {
        // 2x4: chroma rows 0 and 1 serve luma rows 0-1 and 2-3.
        let y = [10, 11, 12, 13, 14, 15, 16, 17];
        let (u, v) = ([1, 2], [3, 4]);
        let mut out = [0u8; 16];
        i420_to_yuyv(&y, &u, &v, 2, 4, &mut out);
        assert_eq!(out, [10, 1, 11, 3, 12, 1, 13, 3, 14, 2, 15, 4, 16, 2, 17, 4]);
    }

    #[test]
    fn rgba_packs_reference_colours() {
        let px = [
            0, 0, 0, 255, 255, 255, 255, 255, // black, white
            255, 0, 0, 255, 255, 0, 0, 255, // red, red
        ];
        let mut out = [0u8; 8];
        rgba_to_yuyv(&px, 2, 2, true, &mut out);
        // Black Y=16, white Y=235, neutral chroma; red: Y=81 Cb=90 Cr=240 (BT.601 limited).
        assert_eq!(&out[..4], &[16, 128, 235, 128]);
        assert_eq!(&out[4..], &[81, 90, 81, 240]);
    }

    #[test]
    fn bgr_order_is_honoured() {
        let px = [0, 0, 255, 0, 0, 0, 255, 0]; // B,G,R,x red twice
        let mut out = [0u8; 4];
        rgba_to_yuyv(&px, 2, 1, false, &mut out);
        assert_eq!(out, [81, 90, 81, 240]);
    }

    #[test]
    fn placeholder_is_neutral_grey() {
        let f = placeholder_frame(4, 2);
        assert_eq!(f.len(), 16);
        assert!(f.chunks_exact(2).all(|p| p == [32, 128]));
    }

    #[test]
    fn usage_change_ignores_repeats() {
        assert_eq!(usage_change(false, 1), Some(true));
        assert_eq!(usage_change(true, 1), None);
        assert_eq!(usage_change(true, 0), Some(false));
        assert_eq!(usage_change(false, 0), None);
        assert_eq!(usage_change(false, 3), Some(true));
    }

    #[test]
    fn module_version_check() {
        assert_eq!(parse_module_version("0.15.4\n"), Some((0, 15)));
        assert_eq!(parse_module_version("0.13"), Some((0, 13)));
        assert_eq!(parse_module_version("1.0.0-rc1"), Some((1, 0)));
        assert_eq!(parse_module_version("garbage"), None);
        let dir = std::env::temp_dir().join(format!("facelight-ver-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("version");
        std::fs::write(&f, "0.15.4\n").unwrap();
        assert_eq!(check_module_version(&f), Ok(Some("0.15.4".into())));
        std::fs::write(&f, "0.13.2\n").unwrap();
        assert!(check_module_version(&f).unwrap_err().contains("too old"));
        assert_eq!(check_module_version(&dir.join("missing")), Ok(None));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn find_loopback_by_label() {
        let dir = std::env::temp_dir().join(format!("facelight-test-{}", std::process::id()));
        for (n, label) in [(0, "Integrated Camera"), (42, "Facelight Camera"), (7, "Other")] {
            let d = dir.join(format!("video{n}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("name"), format!("{label}\n")).unwrap();
        }
        assert_eq!(find_loopback(&dir, "Facelight Camera"), Some(PathBuf::from("/dev/video42")));
        assert_eq!(find_loopback(&dir, "Nope"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
